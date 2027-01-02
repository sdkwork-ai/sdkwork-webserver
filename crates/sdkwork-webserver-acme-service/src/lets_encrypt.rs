use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rcgen::{CertificateParams, DistinguishedName};
use sdkwork_open_acme::instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Identifier, NewAccount, NewOrder, Order,
    OrderStatus, RetryPolicy,
};
use sdkwork_utils_rust::crypto::sha256_hash;

use crate::account_store::AcmeAccountStore;
use crate::challenge_store::ChallengeStore;
use crate::dns::{
    dns01_record_name, dns01_txt_value, Dns01Presenter, Dns01RecordHandle, Dns01RecordRequest,
};
use crate::http_client::AcmeHttpClientFactory;
use crate::model::IssuedCertificateMaterial;
use crate::self_signed::{certificate_evidence_from_pem, generate_key_pair};
use crate::{AcmeConfig, AcmeServiceError, AcmeServiceResult};

/// Ceiling on authorizations walked in one order.
///
/// One authorization per identifier, so this is exactly the identifier ceiling
/// ([`crate::MAX_CERTIFICATE_IDENTIFIERS`]) rather than a second, independently
/// chosen number. The value is restated as a literal so the ACME engine keeps no
/// dependency on the deployment contract; a test pins the two together.
/// A wildcard order spends one authorization per identifier, so a wildcard plus
/// its apex costs two.
const MAX_AUTHORIZATIONS_PER_ORDER: usize = crate::MAX_CERTIFICATE_IDENTIFIERS;

/// Ceiling on the per-identifier failure diagnostics joined into one order
/// failure message: four identifiers cover the engine's own 8-identifier ceiling
/// with room for the CA's sentence each, and the total stays inside the control
/// plane's 512-character failure-detail budget after its own truncation.
const MAX_FAILURE_DIAGNOSTICS: usize = 4;
const MAX_FAILURE_DIAGNOSTIC_CHARS: usize = 384;

/// Process-lifetime fallback (directory URL → serialized credentials) for CA
/// accounts whose durable save failed. The durable store stays the source of
/// truth; this cache only keeps one process from re-creating the same account
/// (and burning the CA account-creation quota) while its disk is failing.
/// Locks are held only for map access, never across awaits.
static FALLBACK_ACCOUNT_CREDENTIALS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::OnceLock::new();

fn fallback_accounts() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    FALLBACK_ACCOUNT_CREDENTIALS.get_or_init(|| std::sync::Mutex::new(Default::default()))
}

fn cache_fallback_account_credentials(
    directory_url: &str,
    credentials: &sdkwork_open_acme::instant_acme::AccountCredentials,
) {
    match serde_json::to_string(credentials) {
        Ok(json) => {
            fallback_accounts()
                .lock()
                .expect("ACME fallback account map lock is never poisoned across awaits")
                .insert(directory_url.to_owned(), json);
        }
        Err(error) => {
            tracing::warn!(%error, "cannot serialize ACME credentials for the in-process fallback");
        }
    }
}

fn fallback_account_credentials(
    directory_url: &str,
) -> Option<sdkwork_open_acme::instant_acme::AccountCredentials> {
    let json = fallback_accounts()
        .lock()
        .expect("ACME fallback account map lock is never poisoned across awaits")
        .get(directory_url)
        .cloned()?;
    serde_json::from_str(&json).ok()
}

/// Persists account credentials with short bounded retries; transient local
/// I/O hiccups must not cost a freshly created CA account.
async fn best_effort_save_account(
    account_store: &dyn AcmeAccountStore,
    directory_url: &str,
    credentials: &sdkwork_open_acme::instant_acme::AccountCredentials,
) -> AcmeServiceResult<()> {
    let mut last_error = None;
    for attempt in 0..3_u32 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
        }
        match account_store.save(directory_url, credentials).await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        AcmeServiceError::provider("ACME account save failed without an error report")
    }))
}

/// How an order proves control of its identifiers.
#[derive(Clone)]
pub(crate) enum AcmeChallengeMode<'a> {
    /// HTTP-01 through the edge webroot. Exact identifiers only.
    Http01,
    /// DNS-01 through a provider presenter or a manual operator flow. The
    /// zone resolver maps each authorization's identifier to its hosted
    /// zone, so certificates spanning multiple zones (and multiple cloud
    /// accounts) renew unattended. The presenter is owned (not borrowed) so
    /// the withdrawal guard can hand surviving challenge records to a
    /// detached task when this future is cancelled mid-flight.
    Dns01 {
        presenter: Arc<dyn Dns01Presenter>,
        zones: &'a dyn crate::dns_zone::DnsZoneResolver,
    },
}

/// Issuance parameters grouped to keep the ACME entry points readable.
pub(crate) struct AcmeIssueParams<'a> {
    pub hostnames: &'a [String],
    pub cert_name: &'a str,
    pub cert_root: &'a str,
    pub key_algorithm: &'a str,
    pub mode: AcmeChallengeMode<'a>,
}

pub async fn issue_lets_encrypt(
    config: &AcmeConfig,
    challenge_store: &ChallengeStore,
    account_store: &dyn AcmeAccountStore,
    client_factory: &dyn AcmeHttpClientFactory,
    params: AcmeIssueParams<'_>,
    operation_timeout: Duration,
) -> AcmeServiceResult<IssuedCertificateMaterial> {
    match tokio::time::timeout(
        operation_timeout,
        issue_lets_encrypt_inner(
            config,
            challenge_store,
            account_store,
            client_factory,
            params,
            operation_timeout,
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(AcmeServiceError::provider(format!(
            "ACME issuance timed out after {} ms",
            operation_timeout.as_millis()
        ))),
    }
}

async fn issue_lets_encrypt_inner(
    config: &AcmeConfig,
    challenge_store: &ChallengeStore,
    account_store: &dyn AcmeAccountStore,
    client_factory: &dyn AcmeHttpClientFactory,
    params: AcmeIssueParams<'_>,
    operation_timeout: Duration,
) -> AcmeServiceResult<IssuedCertificateMaterial> {
    let AcmeIssueParams {
        hostnames,
        cert_name,
        cert_root,
        key_algorithm,
        mode,
    } = params;

    // A wildcard SAN does not cover its own apex, and the CA must prove control
    // of every name the wildcard could expand to. Only DNS-01 can do that, so a
    // wildcard request on the HTTP-01 path is rejected before any order is
    // created rather than failing later at challenge selection.
    if hostnames
        .iter()
        .any(|hostname| is_wildcard_identifier(hostname))
        && matches!(mode, AcmeChallengeMode::Http01)
    {
        return Err(AcmeServiceError::validation(
            "wildcard identifiers require the DNS-01 validation method",
        ));
    }

    // HTTP-01 needs the edge webroot; DNS-01 never touches it, so a deployment
    // that only issues wildcard certificates does not need one configured.
    let webroot = match mode {
        AcmeChallengeMode::Http01 => {
            Some(config.webroot.as_deref().map(Path::new).ok_or_else(|| {
                AcmeServiceError::config(
                    "SDKWORK_WEBSERVER_ACME_WEBROOT is required for Let's Encrypt HTTP-01 issuance",
                )
            })?)
        }
        AcmeChallengeMode::Dns01 { .. } => None,
    };

    // RFC 8659 CAA alignment, engine-side pre-order gate: the profile table
    // (`crate::caa`) records what each known directory can actually issue. An
    // order a directory can never fulfill still consumes the CA's order and
    // failed-validation rate-limit budget before it fails, so refuse it here,
    // where the refusal costs nothing. An unknown directory stays "not
    // evaluable" (the request proceeds), matching the table's own contract.
    if let Some(error) = directory_capability_error(&config.directory_url, hostnames) {
        return Err(error);
    }

    let account = ensure_account(config, account_store, client_factory, true).await?;

    let identifiers = hostnames
        .iter()
        .cloned()
        .map(Identifier::Dns)
        .collect::<Vec<_>>();

    // DNS-01 presentations are owned by the guard so they are withdrawn on
    // every exit path — including the outer operation timeout and the
    // certificate worker's cycle watchdog cancelling this future mid-flight
    // (see `Dns01PresentationGuard`).
    let mut dns01_guard = match &mode {
        AcmeChallengeMode::Dns01 { presenter, .. } => {
            Some(Dns01PresentationGuard::new(Arc::clone(presenter)))
        }
        AcmeChallengeMode::Http01 => None,
    };
    let outcome: AcmeServiceResult<IssuedCertificateMaterial> = async {
        let mut order = account
            .new_order(&NewOrder::new(&identifiers))
            .await
            .map_err(|error| AcmeServiceError::provider(error.to_string()))?;

        // Pass 1: present every challenge response before telling the CA
        // anything. A wildcard order publishes `_acme-challenge.<base>` twice
        // (wildcard and apex authorizations) with distinct TXT values, and the
        // CA may validate authorizations in any order — all records must be in
        // place before the first `set_ready`, or a fast CA validates a missing
        // record and burns a failed validation (Let's Encrypt: 5 failed
        // validations per account per hostname per hour).
        let mut challenge_leases = Vec::with_capacity(hostnames.len());
        let mut authorization_count = 0_usize;
        {
            let mut authorizations = order.authorizations();
            while let Some(result) = authorizations.next().await {
                authorization_count += 1;
                if authorization_count > MAX_AUTHORIZATIONS_PER_ORDER {
                    return Err(AcmeServiceError::provider(format!(
                        "ACME order exceeds {MAX_AUTHORIZATIONS_PER_ORDER} authorizations"
                    )));
                }
                let mut authz =
                    result.map_err(|error| AcmeServiceError::provider(error.to_string()))?;
                if authz.status == AuthorizationStatus::Valid {
                    // Already authorized: reuse it and present nothing. This is
                    // the normal path for a renewal inside the CA's
                    // authorization cache window, and it keeps a wildcard order
                    // from re-publishing a record the CA still considers valid.
                    continue;
                }

                let challenge_type = match mode {
                    AcmeChallengeMode::Http01 => ChallengeType::Http01,
                    AcmeChallengeMode::Dns01 { .. } => ChallengeType::Dns01,
                };
                // Derive the label from `mode` rather than from `challenge_type`:
                // the latter is moved into `authz.challenge(...)` before the error
                // closure could borrow it.
                let challenge_label = challenge_type_label(&mode);
                let challenge = authz.challenge(challenge_type).ok_or_else(|| {
                    AcmeServiceError::provider(format!(
                        "the CA offers no {challenge_label} challenge for this authorization"
                    ))
                })?;

                match &mode {
                    AcmeChallengeMode::Http01 => {
                        let token = challenge.token.clone();
                        let key_auth = challenge.key_authorization().as_str().to_string();
                        let lease = challenge_store
                            .register_scoped(webroot, &token, &key_auth)
                            .await?;
                        challenge_leases.push(lease);
                    }
                    AcmeChallengeMode::Dns01 { presenter, zones } => {
                        // The identifier is rendered with its wildcard marker, so
                        // a `*.example.com` authorization and its apex
                        // authorization both reduce to
                        // `_acme-challenge.example.com` while keeping distinct
                        // TXT values. Both must be published together; the CA may
                        // validate them in either order. The zone resolver picks
                        // the hosted zone per identifier, so certificates
                        // spanning multiple zones/accounts renew unattended.
                        let identifier = challenge.identifier().to_string();
                        let zone_apex = zones.zone_for(&identifier).ok_or_else(|| {
                            AcmeServiceError::validation(format!(
                                "no cloud account is associated with identifier {identifier}; \
                                 associate its zone with a DNS provider account to renew"
                            ))
                        })?;
                        let record_name = dns01_record_name(&identifier)?;
                        let digest = challenge.key_authorization().digest();
                        let record_value = dns01_txt_value(digest.as_ref());
                        let request =
                            Dns01RecordRequest::new(zone_apex, record_name, record_value)?;
                        let handle = presenter.publish(&request).await?;
                        if let Some(guard) = dns01_guard.as_mut() {
                            guard.push(handle);
                        }
                    }
                }
            }
        }

        // DNS-01: give the provider's DNS network time to serve the records it
        // just accepted before the CA validates. HTTP-01 needs no wait — the
        // webroot file is local and visible the moment the lease registers.
        if matches!(mode, AcmeChallengeMode::Dns01 { .. }) && config.dns_propagation_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(config.dns_propagation_delay_ms)).await;
        }

        // Pass 2: tell the CA each challenge is ready. The authorization states
        // were cached on the order in pass 1, so this walk issues no new
        // fetches — only the per-challenge readiness POSTs.
        {
            let mut authorizations = order.authorizations();
            while let Some(result) = authorizations.next().await {
                let mut authz =
                    result.map_err(|error| AcmeServiceError::provider(error.to_string()))?;
                if authz.status == AuthorizationStatus::Valid {
                    continue;
                }
                let challenge_type = match mode {
                    AcmeChallengeMode::Http01 => ChallengeType::Http01,
                    AcmeChallengeMode::Dns01 { .. } => ChallengeType::Dns01,
                };
                let mut challenge = authz.challenge(challenge_type).ok_or_else(|| {
                    AcmeServiceError::provider(format!(
                        "the CA offers no {} challenge for this authorization",
                        challenge_type_label(&mode)
                    ))
                })?;
                challenge
                    .set_ready()
                    .await
                    .map_err(|error| AcmeServiceError::provider(error.to_string()))?;
            }
        }

        let retry_timeout = operation_timeout.min(Duration::from_secs(120));
        let policy = RetryPolicy::default().timeout(retry_timeout);
        let status = order
            .poll_ready(&policy)
            .await
            .map_err(|error| AcmeServiceError::provider(error.to_string()))?;
        if status != OrderStatus::Ready {
            // RFC 8555 §8: the CA records why a validation failed on the
            // challenge object. "not ready: Invalid" alone is not actionable;
            // the CA's own per-identifier explanation is.
            let diagnostics = authorization_failure_diagnostics(&mut order).await;
            return Err(AcmeServiceError::provider(format!(
                "ACME order not ready: {status:?}{diagnostics}"
            )));
        }

        drop(challenge_leases);
        finalize_order_into_material(
            &mut order,
            &policy,
            hostnames,
            cert_root,
            cert_name,
            key_algorithm,
        )
        .await
    }
    .await;

    // Withdraw on both success and failure while an async context is still
    // available, so the normal exit never needs the detached path. A leftover
    // TXT record is a stale credential that a third party could present
    // against the same identifier, so it must not outlive the order. A failed
    // withdrawal is logged but must not mask the issuance outcome. When this
    // future is cancelled instead of completed, the guard's `Drop` is what
    // withdraws the surviving records (a `Drop` cannot `.await`, so it hands
    // them to a detached task bounded by the presenter's request timeouts).
    if let Some(guard) = dns01_guard.as_mut() {
        guard.withdraw().await;
    }
    outcome
}

/// The pre-order directory-capability refusal for `hostnames`, or `None` when
/// the directory can issue them — or is unknown and therefore "not evaluable"
/// (`crate::caa`'s own fail-open contract).
///
/// Extracted from [`issue_lets_encrypt_inner`] so the gate is testable without
/// network access; the refusal must happen before `newOrder` because an order a
/// directory can never fulfill still burns the CA's rate-limit budget.
fn directory_capability_error(
    directory_url: &str,
    hostnames: &[String],
) -> Option<AcmeServiceError> {
    let profile = crate::caa::acme_directory_profile(directory_url)?;
    let wildcard = hostnames
        .iter()
        .any(|hostname| is_wildcard_identifier(hostname));
    if wildcard && !profile.supports_wildcard {
        return Some(AcmeServiceError::validation(format!(
            "the configured ACME directory ({directory_url}) does not issue wildcard \
             certificates; request the apex names without `*` or point the directory URL \
             at a wildcard-capable CA"
        )));
    }
    let unique_identifiers = hostnames
        .iter()
        .map(|hostname| hostname.to_ascii_lowercase())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if unique_identifiers > 1 && !profile.supports_multi_domain {
        return Some(AcmeServiceError::validation(format!(
            "the configured ACME directory ({directory_url}) issues single-domain \
             certificates only; request one certificate per identifier"
        )));
    }
    None
}

/// RFC 8555 §8: the CA records why a validation failed as an RFC 7807 problem
/// document on the challenge object, and the authorization carries the
/// per-identifier state. "ACME order not ready: Invalid" alone tells an
/// operator nothing about which identifier failed or why — a missing DNS record
/// and a refused HTTP token are both just "Invalid" — so the surfaced failure
/// carries the CA's own explanation for every non-valid authorization.
///
/// Best effort and read-only: only non-valid authorizations are inspected, a
/// walk error shortens the report rather than replacing it, and the total stays
/// inside the control plane's failure-detail budget.
async fn authorization_failure_diagnostics(order: &mut Order) -> String {
    let mut failures: Vec<String> = Vec::new();
    let mut authorizations = order.authorizations();
    while let Some(result) = authorizations.next().await {
        let Ok(authz) = result else {
            break;
        };
        if authz.status == AuthorizationStatus::Valid {
            continue;
        }
        let identifier = authz.identifier().to_string();
        let mut reasons: Vec<String> = authz
            .challenges
            .iter()
            .filter_map(|challenge| challenge.error.as_ref())
            .map(format_acme_problem)
            .collect();
        if reasons.is_empty() {
            reasons.push("the CA reported no challenge error (still pending)".to_owned());
        }
        failures.push(format!("{identifier}: {}", reasons.join("; ")));
        if failures.len() >= MAX_FAILURE_DIAGNOSTICS {
            break;
        }
    }
    if failures.is_empty() {
        return String::new();
    }
    let joined = failures.join("; ");
    let mut text = bound_text(&joined, MAX_FAILURE_DIAGNOSTIC_CHARS);
    if text.chars().count() < joined.chars().count() {
        text.push('…');
    }
    format!("; authorization failures: {text}")
}

/// Renders an RFC 7807 problem document as `detail (type)`, skipping absent
/// halves and appending subproblems. `instant-acme`'s own `Display` prefixes
/// every document with "API error", which is noise next to the identifier it
/// explains.
fn format_acme_problem(problem: &sdkwork_open_acme::instant_acme::Problem) -> String {
    let mut text = problem.detail.clone().unwrap_or_default();
    if let Some(problem_type) = &problem.r#type {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push('(');
        text.push_str(problem_type);
        text.push(')');
    }
    for subproblem in &problem.subproblems {
        if !text.is_empty() {
            text.push_str("; ");
        }
        if let Some(identifier) = &subproblem.identifier {
            text.push_str(&identifier.authorized(false).to_string());
            text.push_str(": ");
        }
        if let Some(detail) = &subproblem.detail {
            text.push_str(detail);
        }
        if let Some(problem_type) = &subproblem.r#type {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push('(');
            text.push_str(problem_type);
            text.push(')');
        }
    }
    if text.is_empty() {
        text.push_str("unspecified problem");
    }
    text
}

/// Character-boundary-safe truncation for diagnostic text that may carry
/// non-ASCII vendor messages.
fn bound_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Owns the DNS-01 records published for one order until they are withdrawn.
///
/// The inline [`Dns01PresentationGuard::withdraw`] covers the normal exit.
/// Cancellation — the outer operation timeout in [`issue_lets_encrypt`], or
/// the certificate worker's cycle watchdog dropping the issuance future
/// mid-flight — cannot await, so [`Drop for Dns01PresentationGuard`] hands the
/// surviving records to a detached withdrawal task. Without it, a cancelled
/// order leaks live challenge TXT records for the identifier: a stale
/// credential a third party could present against the same identifier.
struct Dns01PresentationGuard {
    presenter: Arc<dyn Dns01Presenter>,
    published: Vec<Dns01RecordHandle>,
}

impl Dns01PresentationGuard {
    fn new(presenter: Arc<dyn Dns01Presenter>) -> Self {
        Self {
            presenter,
            published: Vec::new(),
        }
    }

    fn push(&mut self, handle: Dns01RecordHandle) {
        self.published.push(handle);
    }

    async fn withdraw(&mut self) {
        withdraw_dns01_presentations(self.presenter.as_ref(), &self.published).await;
        self.published.clear();
    }
}

impl Drop for Dns01PresentationGuard {
    fn drop(&mut self) {
        if self.published.is_empty() {
            return;
        }
        let published = std::mem::take(&mut self.published);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let presenter = Arc::clone(&self.presenter);
                runtime.spawn(async move {
                    withdraw_dns01_presentations(presenter.as_ref(), &published).await;
                });
            }
            Err(_) => tracing::error!(
                record_count = published.len(),
                "no async runtime is available to withdraw published DNS-01 challenge records"
            ),
        }
    }
}

async fn withdraw_dns01_presentations(
    presenter: &dyn Dns01Presenter,
    presentations: &[Dns01RecordHandle],
) {
    for handle in presentations {
        if let Err(error) = presenter.withdraw(handle).await {
            tracing::warn!(
                record_name = %handle.record_name,
                error = %error,
                "failed to withdraw a DNS-01 challenge record"
            );
        }
    }
}

fn is_wildcard_identifier(hostname: &str) -> bool {
    crate::challenge_policy::is_wildcard_identifier(hostname)
}

fn challenge_type_label(mode: &AcmeChallengeMode<'_>) -> &'static str {
    match mode {
        AcmeChallengeMode::Http01 => "http-01",
        AcmeChallengeMode::Dns01 { .. } => "dns-01",
    }
}

/// One challenge response an operator (or a provider adapter) has to present
/// before the CA will validate an authorization.
///
/// This is the engine's public description of a proof, not a protocol object:
/// it is what a control plane persists and what a console renders. It is
/// deliberately free of `instant_acme` types so a caller can store it without
/// linking the ACME client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcmePresentation {
    /// Identifier this presentation proves, with its `*.` marker if wildcard.
    pub identifier: String,
    /// `dns-01` or `http-01`, the ACME wire vocabulary.
    pub challenge_type: String,
    /// Hosted zone apex that owns `record_name`, when the proof is a TXT record.
    pub zone_apex: Option<String>,
    /// Absolute TXT owner (`_acme-challenge.<base>`) for DNS-01.
    pub record_name: Option<String>,
    /// TXT content (base64url key-authorization digest) for DNS-01.
    pub record_value: Option<String>,
    /// Webroot file name (the ACME token) for HTTP-01.
    pub challenge_token: Option<String>,
    /// Hex SHA-256 of the key authorization, recorded for audit.
    pub key_authorization_sha256: String,
    /// Provider-assigned record identity, when the presenter returned one.
    pub provider_record_ref: Option<String>,
    /// `true` when the CA already considers this identifier authorized.
    pub already_valid: bool,
}

/// What the first phase produced: the CA order identity and everything needed to
/// present its challenges.
#[derive(Clone, Debug)]
pub struct AcmePreparedOrder {
    /// The CA's order URL. This is the only thing needed to resume the order:
    /// `sdkwork_open_acme::instant_acme::Account::order(url)` re-fetches its state, so no order
    /// object has to be serialized.
    pub order_url: String,
    /// Directory the order was created against, so a resume can refuse to
    /// continue against a different CA than the one holding the order.
    pub directory_url: String,
    pub presentations: Vec<AcmePresentation>,
}

/// Parameters shared by the two-phase entry points.
pub(crate) struct AcmePrepareParams<'a> {
    pub hostnames: &'a [String],
    pub key_algorithm: &'a str,
    pub mode: AcmeChallengeMode<'a>,
}

pub(crate) struct AcmeCompleteParams<'a> {
    pub order_url: &'a str,
    pub cert_name: &'a str,
    pub cert_root: &'a str,
    pub key_algorithm: &'a str,
    pub mode: AcmeChallengeMode<'a>,
    /// Provider records the caller persisted from [`AcmePresentation`]. Only
    /// these are withdrawn: a manual presentation owns its own records, and a
    /// withdrawal without the provider identity would silently do nothing on
    /// every adapter that deletes by record id.
    pub managed_records: &'a [Dns01RecordHandle],
}

/// Restores or creates the CA account for `config.directory_url`.
///
/// `allow_create` is `false` on the resume path: resuming an order against a
/// freshly created account would replace the identity that owns the order, so a
/// missing account there is a configuration error rather than a reason to
/// register again.
async fn ensure_account(
    config: &AcmeConfig,
    account_store: &dyn AcmeAccountStore,
    client_factory: &dyn AcmeHttpClientFactory,
    allow_create: bool,
) -> AcmeServiceResult<Account> {
    let contact = format!("mailto:{}", config.contact_email);
    // Restore the durable CA account when one exists; otherwise create one
    // account and persist it. Reusing one account avoids the CA account
    // creation rate limit and preserves account identity across renewals.
    // A credentials set whose durable save keeps failing is kept in the
    // process-lifetime fallback so a broken disk cannot burn the CA's
    // account-creation quota (Let's Encrypt: 50 accounts per IP per 3h).
    if let Some(credentials) = account_store.load(&config.directory_url).await? {
        return Account::builder_with_http(client_factory.build()?)
            .from_credentials(credentials)
            .await
            .map_err(|error| AcmeServiceError::provider(format!("restore ACME account: {error}")));
    }
    if let Some(credentials) = fallback_account_credentials(&config.directory_url) {
        tracing::warn!(
            directory = %config.directory_url,
            "durable ACME account store is unreadable or unwritable; reusing the account cached in this process"
        );
        return Account::builder_with_http(client_factory.build()?)
            .from_credentials(credentials)
            .await
            .map_err(|error| AcmeServiceError::provider(format!("restore ACME account: {error}")));
    }
    if !allow_create {
        return Err(AcmeServiceError::config(format!(
            "no ACME account exists for {}; it cannot be recreated while an order for it is in \
             flight",
            config.directory_url
        )));
    }
    let (account, credentials) = Account::builder_with_http(client_factory.build()?)
        .create(
            &NewAccount {
                contact: &[&contact],
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            config.directory_url.clone(),
            None,
        )
        .await
        .map_err(|error| AcmeServiceError::provider(error.to_string()))?;
    if let Err(error) =
        best_effort_save_account(account_store, &config.directory_url, &credentials).await
    {
        tracing::warn!(
            directory = %config.directory_url,
            error = %error,
            "durable ACME account save failed after retries; caching the credentials in this process to avoid burning the CA account quota"
        );
        cache_fallback_account_credentials(&config.directory_url, &credentials);
    }
    Ok(account)
}

/// Phase one: create the CA order and produce every challenge response.
///
/// Nothing is told to the CA here — no `set_ready`. For a managed presentation
/// the records are published so a later [`complete_lets_encrypt`] can validate
/// them; for a manual presentation the caller gets the exact instructions and a
/// human publishes them. This split is what makes operator-in-the-loop issuance
/// possible at all: the single-shot [`issue_lets_encrypt`] cannot yield control
/// between "challenge computed" and "CA asked to validate".
pub(crate) async fn prepare_lets_encrypt(
    config: &AcmeConfig,
    challenge_store: &ChallengeStore,
    account_store: &dyn AcmeAccountStore,
    client_factory: &dyn AcmeHttpClientFactory,
    params: AcmePrepareParams<'_>,
    operation_timeout: Duration,
) -> AcmeServiceResult<AcmePreparedOrder> {
    match tokio::time::timeout(
        operation_timeout,
        prepare_lets_encrypt_inner(
            config,
            challenge_store,
            account_store,
            client_factory,
            params,
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(AcmeServiceError::provider(format!(
            "ACME order preparation timed out after {} ms",
            operation_timeout.as_millis()
        ))),
    }
}

async fn prepare_lets_encrypt_inner(
    config: &AcmeConfig,
    challenge_store: &ChallengeStore,
    account_store: &dyn AcmeAccountStore,
    client_factory: &dyn AcmeHttpClientFactory,
    params: AcmePrepareParams<'_>,
) -> AcmeServiceResult<AcmePreparedOrder> {
    let AcmePrepareParams {
        hostnames,
        key_algorithm,
        mode,
    } = params;
    validate_prepared_request(config, hostnames, key_algorithm, &mode)?;
    let webroot = webroot_for_mode(config, &mode)?;
    directory_capability_guard(config, hostnames)?;

    let account = ensure_account(config, account_store, client_factory, true).await?;
    let identifiers = hostnames
        .iter()
        .cloned()
        .map(Identifier::Dns)
        .collect::<Vec<_>>();
    let mut order = account
        .new_order(&NewOrder::new(&identifiers))
        .await
        .map_err(|error| AcmeServiceError::provider(error.to_string()))?;
    let order_url = order.url().to_string();

    let mut presentations = Vec::with_capacity(hostnames.len());
    let mut authorization_count = 0_usize;
    let mut authorizations = order.authorizations();
    while let Some(result) = authorizations.next().await {
        authorization_count += 1;
        if authorization_count > MAX_AUTHORIZATIONS_PER_ORDER {
            return Err(AcmeServiceError::provider(format!(
                "ACME order exceeds {MAX_AUTHORIZATIONS_PER_ORDER} authorizations"
            )));
        }
        let mut authz = result.map_err(|error| AcmeServiceError::provider(error.to_string()))?;
        let identifier = authz.identifier().to_string();
        if authz.status == AuthorizationStatus::Valid {
            presentations.push(AcmePresentation {
                identifier,
                challenge_type: challenge_type_label(&mode).to_owned(),
                zone_apex: None,
                record_name: None,
                record_value: None,
                challenge_token: None,
                key_authorization_sha256: String::new(),
                provider_record_ref: None,
                already_valid: true,
            });
            continue;
        }
        let challenge_type = match mode {
            AcmeChallengeMode::Http01 => ChallengeType::Http01,
            AcmeChallengeMode::Dns01 { .. } => ChallengeType::Dns01,
        };
        let challenge = authz.challenge(challenge_type).ok_or_else(|| {
            AcmeServiceError::provider(format!(
                "the CA offers no {} challenge for this authorization",
                challenge_type_label(&mode)
            ))
        })?;
        let key_authorization = challenge.key_authorization().as_str().to_string();
        let key_authorization_sha256 = sha256_hash(key_authorization.as_bytes());
        match &mode {
            AcmeChallengeMode::Http01 => {
                // Registered without a lease: the token must outlive this call
                // until `complete_lets_encrypt` has told the CA it is ready, and
                // a scoped lease would unlink the file as soon as this frame
                // returns.
                let token = challenge.token.clone();
                challenge_store.register(webroot, &token, &key_authorization)?;
                presentations.push(AcmePresentation {
                    identifier,
                    challenge_type: "http-01".to_owned(),
                    zone_apex: None,
                    record_name: None,
                    record_value: None,
                    challenge_token: Some(token),
                    key_authorization_sha256,
                    provider_record_ref: None,
                    already_valid: false,
                });
            }
            AcmeChallengeMode::Dns01 { presenter, zones } => {
                let zone_apex = zones.zone_for(&identifier).ok_or_else(|| {
                    AcmeServiceError::validation(format!(
                        "no cloud account is associated with identifier {identifier}; \
                         associate its zone with a DNS provider account to renew"
                    ))
                })?;
                let record_name = dns01_record_name(&identifier)?;
                let digest = challenge.key_authorization().digest();
                let record_value = dns01_txt_value(digest.as_ref());
                let request =
                    Dns01RecordRequest::new(zone_apex, record_name.clone(), record_value.clone())?;
                let handle = presenter.publish(&request).await?;
                presentations.push(AcmePresentation {
                    identifier,
                    challenge_type: "dns-01".to_owned(),
                    zone_apex: Some(request.zone_apex.clone()),
                    record_name: Some(record_name),
                    record_value: Some(record_value),
                    challenge_token: None,
                    key_authorization_sha256,
                    provider_record_ref: handle.provider_record_ref,
                    already_valid: false,
                });
            }
        }
    }

    Ok(AcmePreparedOrder {
        order_url,
        directory_url: config.directory_url.clone(),
        presentations,
    })
}

/// Phase two: resume a prepared order and drive it to issued material.
pub(crate) async fn complete_lets_encrypt(
    config: &AcmeConfig,
    challenge_store: &ChallengeStore,
    account_store: &dyn AcmeAccountStore,
    client_factory: &dyn AcmeHttpClientFactory,
    params: AcmeCompleteParams<'_>,
    operation_timeout: Duration,
) -> AcmeServiceResult<IssuedCertificateMaterial> {
    match tokio::time::timeout(
        operation_timeout,
        complete_lets_encrypt_inner(
            config,
            challenge_store,
            account_store,
            client_factory,
            params,
            operation_timeout,
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(AcmeServiceError::provider(format!(
            "ACME order completion timed out after {} ms",
            operation_timeout.as_millis()
        ))),
    }
}

async fn complete_lets_encrypt_inner(
    config: &AcmeConfig,
    challenge_store: &ChallengeStore,
    account_store: &dyn AcmeAccountStore,
    client_factory: &dyn AcmeHttpClientFactory,
    params: AcmeCompleteParams<'_>,
    operation_timeout: Duration,
) -> AcmeServiceResult<IssuedCertificateMaterial> {
    let AcmeCompleteParams {
        order_url,
        cert_name,
        cert_root,
        key_algorithm,
        mode,
        managed_records,
    } = params;
    crate::issue::validate_certificate_name(cert_name)?;
    if let Err(reason) = sdkwork_deploy_core::validate_certificate_key_algorithm(key_algorithm) {
        return Err(AcmeServiceError::validation(format!(
            "keyAlgorithm {reason}"
        )));
    }
    let webroot = webroot_for_mode(config, &mode)?;
    let account = ensure_account(config, account_store, client_factory, false).await?;
    let mut order = account
        .order(order_url.to_owned())
        .await
        .map_err(|error| AcmeServiceError::provider(error.to_string()))?;

    let mut tokens = Vec::new();
    let mut authorization_count = 0_usize;
    {
        let mut authorizations = order.authorizations();
        while let Some(result) = authorizations.next().await {
            authorization_count += 1;
            if authorization_count > MAX_AUTHORIZATIONS_PER_ORDER {
                return Err(AcmeServiceError::provider(format!(
                    "ACME order exceeds {MAX_AUTHORIZATIONS_PER_ORDER} authorizations"
                )));
            }
            let mut authz =
                result.map_err(|error| AcmeServiceError::provider(error.to_string()))?;
            if authz.status == AuthorizationStatus::Valid {
                continue;
            }
            let challenge_type = match mode {
                AcmeChallengeMode::Http01 => ChallengeType::Http01,
                AcmeChallengeMode::Dns01 { .. } => ChallengeType::Dns01,
            };
            let mut challenge = authz.challenge(challenge_type).ok_or_else(|| {
                AcmeServiceError::provider(format!(
                    "the CA offers no {} challenge for this authorization",
                    challenge_type_label(&mode)
                ))
            })?;
            if matches!(mode, AcmeChallengeMode::Http01) {
                tokens.push(challenge.token.clone());
            }
            challenge
                .set_ready()
                .await
                .map_err(|error| AcmeServiceError::provider(error.to_string()))?;
        }
    }

    let retry_timeout = operation_timeout;
    let outcome = async {
        let policy = RetryPolicy::default().timeout(retry_timeout);
        let status = order
            .poll_ready(&policy)
            .await
            .map_err(|error| AcmeServiceError::provider(error.to_string()))?;
        if status != OrderStatus::Ready {
            let diagnostics = authorization_failure_diagnostics(&mut order).await;
            return Err(AcmeServiceError::provider(format!(
                "ACME order not ready: {status:?}{diagnostics}"
            )));
        }
        let hostnames = order_identifier_names(&mut order).await?;
        finalize_order_into_material(
            &mut order,
            &policy,
            &hostnames,
            cert_root,
            cert_name,
            key_algorithm,
        )
        .await
    }
    .await;

    // Clear the HTTP-01 tokens this exchange presented, on both exit paths: a
    // leftover file is a live proof nobody owns any more.
    for token in &tokens {
        challenge_store.clear_token(webroot, token);
    }
    withdraw_records(&mode, managed_records).await;
    outcome
}

/// Withdraws provider-published records through the same presenter that
/// published them. A failure is logged, never surfaced: the certificate outcome
/// is what the caller needs, and a stale-record report belongs in the log.
async fn withdraw_records(mode: &AcmeChallengeMode<'_>, records: &[Dns01RecordHandle]) {
    let AcmeChallengeMode::Dns01 { presenter, .. } = mode else {
        return;
    };
    for handle in records {
        if let Err(error) = presenter.withdraw(handle).await {
            tracing::warn!(
                record_name = %handle.record_name,
                error = %error,
                "failed to withdraw a DNS-01 challenge record"
            );
        }
    }
}

/// Identifier names currently attached to a resumed order, in the same
/// normalized form `finalize_order_into_material` needs for the CSR.
async fn order_identifier_names(order: &mut Order) -> AcmeServiceResult<Vec<String>> {
    let mut names = Vec::new();
    let mut identifiers = order.identifiers();
    while let Some(result) = identifiers.next().await {
        let identifier = result.map_err(|error| AcmeServiceError::provider(error.to_string()))?;
        names.push(identifier.to_string());
    }
    Ok(names)
}

fn webroot_for_mode<'a>(
    config: &'a AcmeConfig,
    mode: &AcmeChallengeMode<'_>,
) -> AcmeServiceResult<Option<&'a Path>> {
    match mode {
        AcmeChallengeMode::Http01 => {
            let webroot = config.webroot.as_deref().map(Path::new).ok_or_else(|| {
                AcmeServiceError::config(
                    "SDKWORK_WEBSERVER_ACME_WEBROOT is required for Let's Encrypt HTTP-01 issuance",
                )
            })?;
            Ok(Some(webroot))
        }
        AcmeChallengeMode::Dns01 { .. } => Ok(None),
    }
}

fn directory_capability_guard(config: &AcmeConfig, hostnames: &[String]) -> AcmeServiceResult<()> {
    match directory_capability_error(&config.directory_url, hostnames) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Request validation shared by both phases.
fn validate_prepared_request(
    config: &AcmeConfig,
    hostnames: &[String],
    key_algorithm: &str,
    mode: &AcmeChallengeMode<'_>,
) -> AcmeServiceResult<()> {
    let _ = config;
    if hostnames.is_empty() {
        return Err(AcmeServiceError::validation(
            "certificate identifiers must contain at least one hostname",
        ));
    }
    if hostnames
        .iter()
        .any(|hostname| is_wildcard_identifier(hostname))
        && matches!(mode, AcmeChallengeMode::Http01)
    {
        return Err(AcmeServiceError::validation(
            "wildcard identifiers require the DNS-01 validation method",
        ));
    }
    if let Err(reason) = sdkwork_deploy_core::validate_certificate_key_algorithm(key_algorithm) {
        return Err(AcmeServiceError::validation(format!(
            "keyAlgorithm {reason}"
        )));
    }
    Ok(())
}

/// Generates the key pair, finalizes the CSR, downloads the chain, and computes
/// the X.509 evidence — the tail both issuance paths share.
async fn finalize_order_into_material(
    order: &mut Order,
    policy: &RetryPolicy,
    hostnames: &[String],
    cert_root: &str,
    cert_name: &str,
    key_algorithm: &str,
) -> AcmeServiceResult<IssuedCertificateMaterial> {
    let mut params = CertificateParams::new(hostnames.to_vec())
        .map_err(|error| AcmeServiceError::Internal(error.to_string()))?;
    params.distinguished_name = DistinguishedName::new();
    // RSA-2048 key generation is CPU-bound (100-500 ms); never run it on the
    // async executor.
    let key_algorithm_owned = key_algorithm.to_owned();
    let key_pair = tokio::task::spawn_blocking(move || generate_key_pair(&key_algorithm_owned))
        .await
        .map_err(|error| AcmeServiceError::Internal(format!("join key generation: {error}")))??;
    let csr = params
        .serialize_request(&key_pair)
        .map_err(|error| AcmeServiceError::Internal(error.to_string()))?;
    order
        .finalize_csr(csr.der())
        .await
        .map_err(|error| AcmeServiceError::provider(error.to_string()))?;
    let private_key_pem = key_pair.serialize_pem();
    let cert_chain_pem = order
        .poll_certificate(policy)
        .await
        .map_err(|error| AcmeServiceError::provider(error.to_string()))?;

    let evidence = certificate_evidence_from_pem(&cert_chain_pem)?;
    let cert_dir = format!("{cert_root}/{cert_name}");
    let cert_path = format!("{cert_dir}/fullchain.pem");
    let key_path = format!("{cert_dir}/privkey.pem");

    let material = IssuedCertificateMaterial {
        cert_name: cert_name.to_string(),
        cert_type: 1,
        issuer: evidence.issuer,
        subject: evidence.subject,
        san_list: evidence.san_list,
        serial_sha256: evidence.serial_sha256,
        fingerprint_sha256: evidence.fingerprint_sha256,
        spki_sha256: evidence.spki_sha256,
        chain_sha256: evidence.chain_sha256,
        key_algorithm: evidence.key_algorithm,
        cert_pem: cert_chain_pem.clone(),
        private_key_pem: private_key_pem.clone(),
        chain_pem: Some(cert_chain_pem),
        not_before: evidence.not_before,
        not_after: evidence.not_after,
        cert_path: cert_path.clone(),
        key_path: key_path.clone(),
        chain_path: None,
    };
    // Make `cert_path`/`key_path` true on disk: single-host edges
    // (deb/rpm) terminate TLS directly from these canonical paths, so a
    // renewal is an in-place atomic replace the running edge picks up on
    // its next reload - no manual material copy. A failed export is
    // logged and does not fail the issuance (the material is durable in
    // the database; the edge keeps serving its previous certificate).
    if let Err(export_error) = crate::material_export::export_material_to_disk(&material).await {
        tracing::warn!(
            cert_name = %material.cert_name,
            error = %export_error,
            "issued material disk export failed; the canonical certificate paths are stale"
        );
    }
    Ok(material)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_detection_handles_case_and_leading_dots() {
        assert!(is_wildcard_identifier("*.example.com"));
        assert!(is_wildcard_identifier("*.EXAMPLE.COM"));
        // A leading dot is tolerated because some callers normalize a trailing
        // dot into a leading one before reaching the engine.
        assert!(is_wildcard_identifier(".*.example.com"));
        assert!(!is_wildcard_identifier("example.com"));
        // Only a single leading label is a wildcard; a mid-name `*` is not.
        assert!(!is_wildcard_identifier("a.*.example.com"));
        assert!(!is_wildcard_identifier("*"));
    }

    #[test]
    fn challenge_labels_are_the_acme_wire_tokens() {
        assert_eq!(challenge_type_label(&AcmeChallengeMode::Http01), "http-01");
        let presenter = Arc::new(crate::dns::InMemoryDns01Presenter::new());
        let zones = crate::dns_zone::SingleZoneResolver {
            zone_apex: "example.com".to_owned(),
        };
        assert_eq!(
            challenge_type_label(&AcmeChallengeMode::Dns01 {
                presenter,
                zones: &zones,
            }),
            "dns-01"
        );
    }

    #[test]
    fn the_authorization_ceiling_matches_the_identifier_ceiling() {
        // The engine walks at most one authorization per requested identifier,
        // so the two bounds must be the same number. Restating it (instead of
        // importing the deployment contract) is what makes this assertion worth
        // having: it is the reminder that they cannot drift.
        assert_eq!(
            MAX_AUTHORIZATIONS_PER_ORDER,
            crate::MAX_CERTIFICATE_IDENTIFIERS
        );
        assert_eq!(MAX_AUTHORIZATIONS_PER_ORDER, 8);
    }

    #[test]
    fn wildcard_detection_is_shared_with_the_challenge_policy() {
        // One predicate, two consumers: if these ever disagree, a wildcard order
        // can be routed to HTTP-01 and rejected by the CA instead of by policy.
        use crate::challenge_policy::is_wildcard_identifier as policy_wildcard;
        for hostname in [
            "*.example.com",
            "*.EXAMPLE.COM",
            ".*.example.com",
            "a.*.example.com",
            "*",
            "example.com",
        ] {
            assert_eq!(
                is_wildcard_identifier(hostname),
                policy_wildcard(hostname),
                "wildcard predicate disagreed for `{hostname}`"
            );
        }
    }

    #[test]
    fn a_wildcard_order_to_a_wildcardless_directory_is_refused_before_any_order() {
        // Buypass's profile records `supports_wildcard: false`; the gate must
        // cost nothing (no account, no order, no rate-limit budget) and name the
        // fix in its message.
        let error = directory_capability_error(
            "https://api.buypass.com/acme/directory",
            &["*.example.com".to_owned()],
        )
        .expect("wildcard to Buypass must be refused");
        let message = error.to_string();
        assert!(message.contains("wildcard"), "{message}");
        assert!(message.contains("api.buypass.com"), "{message}");
    }

    #[test]
    fn a_multi_domain_order_to_a_single_domain_directory_is_refused() {
        let error = directory_capability_error(
            "https://acme.ssl.com/sslcom-dv-ecc",
            &["example.com".to_owned(), "example.org".to_owned()],
        )
        .expect("two identifiers to SSL.com must be refused");
        assert!(error.to_string().contains("single-domain"));
    }

    #[test]
    fn let_s_encrypt_directories_accept_wildcard_and_multi_domain_orders() {
        for directory in [
            "https://acme-v02.api.letsencrypt.org/directory",
            "https://acme-staging-v02.api.letsencrypt.org/directory",
        ] {
            for hostnames in [
                vec!["*.example.com".to_owned()],
                vec!["*.example.com".to_owned(), "example.com".to_owned()],
                vec!["a.example.com".to_owned(), "b.example.com".to_owned()],
            ] {
                assert!(
                    directory_capability_error(directory, &hostnames).is_none(),
                    "{directory} must accept {hostnames:?}"
                );
            }
        }
    }

    #[test]
    fn case_folded_identifiers_count_as_one_multi_domain_entry() {
        // `EXAMPLE.com` and `example.com` are one identifier to the CA; a
        // case-duplicated request must not be refused as multi-domain.
        assert!(directory_capability_error(
            "https://acme.ssl.com/sslcom-dv-ecc",
            &["EXAMPLE.com".to_owned(), "example.com".to_owned()],
        )
        .is_none());
    }

    #[test]
    fn an_unknown_directory_is_not_evaluable_and_is_not_gated() {
        // The profile table's own contract: unknown means "not evaluable", so
        // the request proceeds and the CA decides.
        assert!(directory_capability_error(
            "https://acme.example.test/directory",
            &["*.example.com".to_owned(), "extra.example.com".to_owned()],
        )
        .is_none());
    }

    #[test]
    fn problem_formatting_names_detail_and_type_without_the_api_error_prefix() {
        use sdkwork_open_acme::instant_acme::{Problem, Subproblem};
        let problem = Problem {
            r#type: Some("urn:ietf:params:acme:error:dns".to_owned()),
            detail: Some("DNS problem: NXDOMAIN looking up TXT".to_owned()),
            status: Some(400),
            subproblems: vec![],
        };
        assert_eq!(
            format_acme_problem(&problem),
            "DNS problem: NXDOMAIN looking up TXT (urn:ietf:params:acme:error:dns)"
        );

        let bare = Problem {
            r#type: None,
            detail: None,
            status: None,
            subproblems: vec![Subproblem {
                identifier: None,
                r#type: Some("urn:ietf:params:acme:error:caa".to_owned()),
                detail: Some("CAA record forbids issuance".to_owned()),
            }],
        };
        // A subproblem carries the explanation, so the document needs no
        // placeholder of its own.
        assert_eq!(
            format_acme_problem(&bare),
            "CAA record forbids issuance (urn:ietf:params:acme:error:caa)"
        );

        let empty = Problem {
            r#type: None,
            detail: None,
            status: None,
            subproblems: vec![],
        };
        assert_eq!(format_acme_problem(&empty), "unspecified problem");
    }

    #[test]
    fn diagnostic_bounding_is_character_safe_and_marks_the_cut() {
        let multibyte = "域名问题".repeat(200);
        let bounded = bound_text(&multibyte, 10);
        assert_eq!(bounded.chars().count(), 10);
        // A cut must not panic on a multi-byte boundary and stays valid UTF-8.
        assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
        let short = bound_text("ok", 10);
        assert_eq!(short, "ok");
    }
}
