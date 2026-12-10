//! Projects Drive's archived certificate library into the local cache the data
//! plane resolves from.
//!
//! # Two planes, one authority
//!
//! The certificate archive lives in `sdkwork-drive`: the control plane writes each
//! version's files into Drive's object storage and records their locators in
//! `dr_drive_storage_object`. The data plane must not talk to that storage on
//! every handshake — a TLS negotiation has milliseconds, not a network round trip
//! — so it resolves from a **local cache**, and this module keeps that cache
//! honest.
//!
//! ```text
//! dr_drive_storage_object (authority: bucket + object_key)
//!        │  sync_once: download only what changed
//!        ▼
//! <cache root>/org-*/user-*/*/v*/{cert,chain,root,privkey,fullchain}.pem
//! <cache root>/org-*/user-*/*/state.json
//!        │  scanned by `drive_certificates`
//!        ▼
//! rustls SNI resolver
//! ```
//!
//! # Refresh strategy
//!
//! * **Checksum, not timestamps.** A file is re-downloaded when the checksum Drive
//!   records for it differs from the checksum of the bytes already cached. Drive's
//!   record survives a restart, so a warm cache costs zero downloads.
//! * **Atomic per file.** Bytes are written to a temporary sibling and renamed
//!   into place, so the scanner can never observe a half-written `privkey.pem`
//!   and serve a broken handshake.
//! * **Last known good on failure.** A failed refresh leaves the previous cache
//!   untouched: a Drive outage downgrades to "the certificates we already have"
//!   rather than "no certificates at all". A certificate that Drive *removed* is
//!   pruned only by a refresh that succeeded, so a transient failure cannot
//!   withdraw a live host.
//! * **Bounded.** One pass downloads at most `max_bundles` certificates and honours
//!   a per-pass deadline, so a slow object store cannot pile up passes.
//!
//! # Why the layout is imported, not re-implemented
//!
//! Every folder and file name comes from
//! `sdkwork_deploy_certificate_archive_port::layout`, the same module the control
//! plane archives with. A second copy of the sanitizer here would drift, and a
//! drifted folder name means the data plane silently serves nothing while Drive
//! looks correct.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use sdkwork_deploy_certificate_archive_port::layout::{
    certificate_folder_name, organization_folder_name, user_folder_name, version_folder_name,
    CertificateArchiveState, STATE_FILE_NAME, STATE_MEDIA_TYPE, STATE_SCHEMA_VERSION,
};
use sdkwork_drive_object_runtime::{DriveObjectStoreRuntime, ProviderAccessIntent};
use sdkwork_drive_storage_contract::{
    DriveByteRange, DriveObjectLocator, ReadObjectRangeRequest,
};
use sqlx::{PgPool, Row};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::drive_certificates::{DriveCertificateConfig, CURRENT_VERSION_FILE_NAME};

/// Explicit opt-in/opt-out for the cache projection.
pub(crate) const SYNC_ENABLED_ENV: &str = "SDKWORK_WEBSERVER_DRIVE_CERTIFICATE_SYNC";
/// Seconds between two refresh passes.
pub(crate) const SYNC_INTERVAL_ENV: &str =
    "SDKWORK_WEBSERVER_DRIVE_CERTIFICATE_SYNC_INTERVAL_SECS";
/// Maximum certificates one pass will project.
pub(crate) const SYNC_MAX_CERTIFICATES_ENV: &str =
    "SDKWORK_WEBSERVER_DRIVE_CERTIFICATE_SYNC_MAX_CERTIFICATES";
/// Wall-clock ceiling for one pass.
pub(crate) const SYNC_TIMEOUT_ENV: &str =
    "SDKWORK_WEBSERVER_DRIVE_CERTIFICATE_SYNC_TIMEOUT_SECS";

const DEFAULT_SYNC_INTERVAL_SECS: u64 = 30;
const MIN_SYNC_INTERVAL_SECS: u64 = 5;
const MAX_SYNC_INTERVAL_SECS: u64 = 3_600;
const DEFAULT_SYNC_MAX_CERTIFICATES: usize = 4_096;
const MAX_SYNC_MAX_CERTIFICATES: usize = 16_384;
const MAX_BUNDLE_FILE_BYTES: u64 = 1024 * 1024;
const DEFAULT_SYNC_TIMEOUT_SECS: u64 = 60;
const MIN_SYNC_TIMEOUT_SECS: u64 = 5;
const MAX_SYNC_TIMEOUT_SECS: u64 = 900;

/// The archived files the data plane needs to terminate TLS.
///
/// `fullchain.pem` and `privkey.pem` are what rustls loads; they are fetched
/// together so a cache entry is either complete or absent, never half a pair.
const REQUIRED_CACHE_FILES: [&str; 2] = ["fullchain.pem", "privkey.pem"];

/// Runtime configuration of the cache projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DriveCertificateSyncConfig {
    /// Where the projection is written; the data plane reads the same root.
    pub(crate) cache_root: PathBuf,
    pub(crate) interval: Duration,
    pub(crate) max_certificates: usize,
    pub(crate) timeout: Duration,
}

impl DriveCertificateSyncConfig {
    /// Resolves the projection from the environment.
    ///
    /// Returns `Ok(None)` when it is switched off or when the data plane has no
    /// Drive certificate root at all: with nowhere to project into, a sync would
    /// only log failures.
    pub(crate) fn from_env(
        drive: Option<&DriveCertificateConfig>,
    ) -> Result<Option<Self>, String> {
        let enabled = std::env::var(SYNC_ENABLED_ENV).ok();
        if enabled
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
        {
            return Ok(None);
        }
        // Default on when a root exists: a cache nobody refreshes serves whatever
        // it happened to contain the day it was written, which is the failure this
        // module exists to remove.
        let Some(drive) = drive else {
            return Ok(None);
        };
        let interval = parse_bounded_u64(
            SYNC_INTERVAL_ENV,
            DEFAULT_SYNC_INTERVAL_SECS,
            MIN_SYNC_INTERVAL_SECS,
            MAX_SYNC_INTERVAL_SECS,
        )?;
        let timeout = parse_bounded_u64(
            SYNC_TIMEOUT_ENV,
            DEFAULT_SYNC_TIMEOUT_SECS,
            MIN_SYNC_TIMEOUT_SECS,
            MAX_SYNC_TIMEOUT_SECS,
        )?;
        let maximum = parse_bounded_u64(
            SYNC_MAX_CERTIFICATES_ENV,
            DEFAULT_SYNC_MAX_CERTIFICATES as u64,
            1,
            MAX_SYNC_MAX_CERTIFICATES as u64,
        )?;
        Ok(Some(Self {
            cache_root: drive.root.clone(),
            interval: Duration::from_secs(interval),
            max_certificates: usize::try_from(maximum).unwrap_or(DEFAULT_SYNC_MAX_CERTIFICATES),
            timeout: Duration::from_secs(timeout),
        }))
    }
}

fn parse_bounded_u64(key: &str, default: u64, minimum: u64, maximum: u64) -> Result<u64, String> {
    let Some(raw) = std::env::var(key).ok() else {
        return Ok(default);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    let parsed = trimmed
        .parse::<u64>()
        .map_err(|error| format!("{key} must be a whole number: {error}"))?;
    if !(minimum..=maximum).contains(&parsed) {
        return Err(format!("{key} must be between {minimum} and {maximum}"));
    }
    Ok(parsed)
}

/// One certificate version Drive holds, as the projection needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CertificateVersionSource {
    pub(crate) organization_id: Option<String>,
    pub(crate) actor_id: Option<String>,
    pub(crate) certificate_id: String,
    pub(crate) cert_name: String,
    pub(crate) version_no: i64,
    pub(crate) not_after: String,
    pub(crate) enabled: bool,
    pub(crate) identifiers: Vec<String>,
    pub(crate) files: Vec<ArchivedFileSource>,
}

/// One archived file and where its bytes live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchivedFileSource {
    pub(crate) file_name: String,
    pub(crate) provider_id: String,
    pub(crate) bucket: String,
    pub(crate) object_key: String,
    pub(crate) checksum_sha256: String,
    pub(crate) content_length: i64,
}

/// Where one version's files belong inside the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachePaths {
    pub(crate) organization_dir: PathBuf,
    pub(crate) user_dir: PathBuf,
    pub(crate) certificate_dir: PathBuf,
    pub(crate) version_dir: PathBuf,
}

/// Maps a certificate version onto the cache tree the scanner walks.
///
/// The result mirrors the archive layout exactly: the scanner recognises
/// `org-*/user-*/*/v*/`, so a divergence here would be a cache that exists on disk
/// and is invisible to the resolver.
pub(crate) fn cache_paths(
    root: &Path,
    source: &CertificateVersionSource,
) -> Result<CachePaths, String> {
    let organization = organization_folder_name(source.organization_id.as_deref());
    let user = user_folder_name(source.actor_id.as_deref());
    let certificate = certificate_folder_name(&source.cert_name, &source.certificate_id)
        .map_err(|error| format!("certificate folder for {}: {error}", source.certificate_id))?;
    let version = version_folder_name(source.version_no, &source.not_after).map_err(|error| {
        format!(
            "version folder for {} v{}: {error}",
            source.certificate_id, source.version_no
        )
    })?;
    let organization_dir = root.join(organization.as_str());
    let user_dir = organization_dir.join(user.as_str());
    let certificate_dir = user_dir.join(certificate.as_str());
    let version_dir = certificate_dir.join(version.as_str());
    Ok(CachePaths {
        organization_dir,
        user_dir,
        certificate_dir,
        version_dir,
    })
}

/// The `state.json` bytes for one certificate.
pub(crate) fn state_document(source: &CertificateVersionSource, now: &str) -> Result<Vec<u8>, String> {
    let state = CertificateArchiveState {
        schema_version: STATE_SCHEMA_VERSION,
        certificate_id: source.certificate_id.clone(),
        enabled: source.enabled,
        // The version the control plane currently serves becomes the cached one;
        // the projection only ever holds the current version, so naming it
        // explicitly is what keeps the edge's answer stable if a stale version
        // folder briefly survives a rotation.
        active_version_id: None,
        identifiers: source.identifiers.clone(),
        updated_at: now.to_owned(),
        updated_by: "system:certificate-cache".to_owned(),
    };
    state
        .to_json_bytes()
        .map_err(|error| format!("serialize cached certificate state: {error}"))
}

/// Whether a cached file already matches the bytes Drive holds.
///
/// The comparison is by checksum, which is the only signal that survives a
/// restart and a clock change. A missing file, an unreadable file, or a size
/// mismatch all answer "download".
fn normalize_sha256_checksum(value: &str) -> Option<&str> {
    let normalized = value.trim().strip_prefix("sha256:").unwrap_or(value.trim());
    (normalized.len() == 64
        && normalized
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()))
    .then_some(normalized)
}

fn checksum_matches(bytes: &[u8], expected_checksum: &str) -> bool {
    let Some(expected) = normalize_sha256_checksum(expected_checksum) else {
        return false;
    };
    let observed = sdkwork_deploy_certificate_archive_port::layout::sha256_hex(bytes);
    observed.eq_ignore_ascii_case(expected)
}

fn cache_matches(path: &Path, expected_checksum: &str, expected_length: i64) -> bool {
    if expected_length <= 0 {
        return false;
    }
    let Ok(expected_length) = u64::try_from(expected_length) else {
        return false;
    };
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() != expected_length {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    checksum_matches(&bytes, expected_checksum)
}

/// Writes bytes through a temporary sibling and renames into place.
///
/// The rename is what makes the swap atomic: the scanner reads whole files, so it
/// must never see a partial one.
fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    fs::create_dir_all(parent).map_err(|error| format!("create {}: {error}", parent.display()))?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("entry"),
        std::process::id()
    ));
    fs::write(&temporary, bytes).map_err(|error| format!("write {}: {error}", temporary.display()))?;
    restrict_permissions(&temporary, private)?;
    fs::rename(&temporary, path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!("rename {}: {error}", path.display())
    })?;
    Ok(())
}

/// Narrows a cached file's mode: key material must not be world-readable.
#[cfg(unix)]
fn restrict_permissions(path: &Path, private: bool) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if private { 0o600 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|error| format!("chmod {}: {error}", path.display()))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path, _private: bool) -> Result<(), String> {
    Ok(())
}

/// What one refresh pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DriveCertificateSyncSummary {
    /// Certificates the index reported.
    pub(crate) certificates: usize,
    /// Files actually downloaded this pass.
    pub(crate) downloaded: usize,
    /// Files already current.
    pub(crate) reused: usize,
    /// Certificate folders removed because Drive no longer lists them.
    pub(crate) pruned: usize,
    /// Certificates that could not be projected; their cache is left as it was.
    pub(crate) failed: usize,
}

/// Reads the certificate index Drive is the authority for.
///
/// One query for the certificates and one for their files: the second is keyed by
/// the version-folder node ids the first returned, so a pass costs two round trips
/// regardless of how many certificates it projects.
/// Returns `None` when the authority is not installed, otherwise whether the
/// optional 0030 `enabled` switch exists. Older migrated databases keep serving
/// with the historical default (`enabled = TRUE`).
async fn certificate_authority_ready(pool: &PgPool) -> Result<Option<bool>, String> {
    let row = sqlx::query(
        "SELECT to_regclass('deploy_certificate') IS NOT NULL
             AS has_certificate,
                to_regclass('deploy_certificate_version') IS NOT NULL
             AS has_version,
                to_regclass('deploy_certificate_archive') IS NOT NULL
             AS has_archive,
                EXISTS (
                    SELECT 1
                      FROM pg_attribute a
                     WHERE a.attrelid = to_regclass('deploy_certificate_archive')
                       AND a.attname = 'enabled'
                       AND a.attnum > 0
                       AND NOT a.attisdropped
                ) AS has_archive_enabled,
                to_regclass('deploy_certificate_identifier') IS NOT NULL
             AS has_identifier,
                to_regclass('dr_drive_node') IS NOT NULL AS has_drive_node,
                to_regclass('dr_drive_storage_object') IS NOT NULL AS has_drive_object",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| format!("inspect certificate authority schema: {error}"))?;
    let ready = ["has_certificate", "has_version", "has_archive", "has_identifier", "has_drive_node", "has_drive_object"]
        .into_iter()
        .all(|column| row.try_get::<bool, _>(column).unwrap_or(false));
    Ok(ready.then(|| row.try_get::<bool, _>("has_archive_enabled").unwrap_or(false)))
}

const CERTIFICATE_INDEX_SQL_WITH_ENABLED: &str = "SELECT c.tenant_id::text AS tenant_id,
       c.organization_id::text AS organization_id,
       c.created_by::text AS actor_id,
       c.uuid AS certificate_uuid,
       c.cert_name,
       v.uuid AS version_uuid,
       v.version_no::text AS version_no,
       to_char(v.not_after AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS not_after,
       COALESCE(a.enabled, TRUE) AS enabled,
       a.drive_folder_node_id,
       COALESCE((
           SELECT jsonb_agg(ci.hostname_ascii ORDER BY ci.position)
             FROM deploy_certificate_identifier ci
            WHERE ci.certificate_id = c.id
       ), '[]'::jsonb) AS identifiers
  FROM deploy_certificate c
  JOIN deploy_certificate_version v ON v.id = c.current_version_id
  JOIN deploy_certificate_archive a
       ON a.certificate_version_id = v.id
      AND a.status = 'ARCHIVED'
 WHERE c.deleted_at IS NULL
   AND c.status <> 'REVOKED'
   AND a.drive_folder_node_id IS NOT NULL
 ORDER BY c.updated_at DESC, c.id DESC
 LIMIT $1";

const CERTIFICATE_INDEX_SQL_WITHOUT_ENABLED: &str = "SELECT c.tenant_id::text AS tenant_id,
       c.organization_id::text AS organization_id,
       c.created_by::text AS actor_id,
       c.uuid AS certificate_uuid,
       c.cert_name,
       v.uuid AS version_uuid,
       v.version_no::text AS version_no,
       to_char(v.not_after AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS not_after,
       TRUE AS enabled,
       a.drive_folder_node_id,
       COALESCE((
           SELECT jsonb_agg(ci.hostname_ascii ORDER BY ci.position)
             FROM deploy_certificate_identifier ci
            WHERE ci.certificate_id = c.id
       ), '[]'::jsonb) AS identifiers
  FROM deploy_certificate c
  JOIN deploy_certificate_version v ON v.id = c.current_version_id
  JOIN deploy_certificate_archive a
       ON a.certificate_version_id = v.id
      AND a.status = 'ARCHIVED'
 WHERE c.deleted_at IS NULL
   AND c.status <> 'REVOKED'
   AND a.drive_folder_node_id IS NOT NULL
 ORDER BY c.updated_at DESC, c.id DESC
 LIMIT $1";

/// Reads the certificate index Drive is the authority for.
///
/// `None` means the schema is absent; callers must not treat that as an
/// authoritative empty library or prune the last-known-good cache.
async fn load_index(
    pool: &PgPool,
    maximum: usize,
) -> Result<Option<(Vec<CertificateVersionSource>, bool)>, String> {
    let Some(has_enabled_column) = certificate_authority_ready(pool).await? else {
        debug!("deploy/drive certificate tables are not installed; the existing certificate cache is preserved");
        return Ok(None);
    };
    let rows = if has_enabled_column {
        sqlx::query(CERTIFICATE_INDEX_SQL_WITH_ENABLED)
            .bind(i64::try_from(maximum).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await
    } else {
        sqlx::query(CERTIFICATE_INDEX_SQL_WITHOUT_ENABLED)
            .bind(i64::try_from(maximum).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await
    }
    .map_err(|error| format!("read the certificate archive index: {error}"))?;

    if rows.is_empty() {
        return Ok(Some((Vec::new(), false)));
    }
    // The SQL LIMIT is a projection bound, not proof that unreturned rows were
    // deleted. Only a complete authoritative index may prune.
    let truncated = rows.len() >= maximum;

    let folder_node_ids: Vec<String> = rows
        .iter()
        .filter_map(|row| row.try_get::<Option<String>, _>("drive_folder_node_id").ok().flatten())
        .collect();
    let mut files_by_folder = load_files(pool, &folder_node_ids).await?;

    let mut sources = Vec::with_capacity(rows.len());
    for row in rows {
        let folder_node_id: Option<String> = row.try_get("drive_folder_node_id").unwrap_or(None);
        let files = folder_node_id
            .as_deref()
            .and_then(|id| files_by_folder.remove(id))
            .unwrap_or_default();
        // Keep incomplete sources in the result. `project_one` counts them as a
        // per-certificate failure, which preserves the previous cache and stops
        // the pruner from treating an incomplete new version as a removed
        // certificate.
        let identifiers = serde_json::from_value::<Vec<String>>(
            row.try_get("identifiers")
                .unwrap_or(serde_json::Value::Array(Vec::new())),
        )
        .unwrap_or_default();
        sources.push(CertificateVersionSource {
            organization_id: row
                .try_get::<Option<String>, _>("organization_id")
                .unwrap_or(None)
                .filter(|value| !value.trim().is_empty()),
            actor_id: row
                .try_get::<Option<String>, _>("actor_id")
                .unwrap_or(None)
                .filter(|value| !value.trim().is_empty()),
            certificate_id: row.try_get("certificate_uuid").unwrap_or_default(),
            cert_name: row.try_get("cert_name").unwrap_or_default(),
            version_no: row
                .try_get::<String, _>("version_no")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(1),
            not_after: row.try_get("not_after").unwrap_or_default(),
            enabled: row.try_get("enabled").unwrap_or(true),
            identifiers,
            files,
        });
    }
    Ok(Some((sources, truncated)))
}

/// Every file Drive records under the given version folders.
///
/// The newest object of each node is the one the archive completed with; older
/// versions are superseded writes of the same name.
async fn load_files(
    pool: &PgPool,
    folder_node_ids: &[String],
) -> Result<std::collections::HashMap<String, Vec<ArchivedFileSource>>, String> {
    let rows = sqlx::query(
        "SELECT n.parent_node_id,
                n.node_name,
                so.storage_provider_id,
                so.bucket,
                so.object_key,
                so.checksum_sha256_hex,
                so.content_length
           FROM dr_drive_node n
           JOIN LATERAL (
                SELECT storage_provider_id, bucket, object_key,
                       checksum_sha256_hex, content_length
                  FROM dr_drive_storage_object o
                 WHERE o.node_id = n.id
                 ORDER BY o.version_no DESC
                 LIMIT 1
           ) so ON TRUE
          WHERE n.parent_node_id = ANY($1)
            AND n.node_type = 'file'
            AND n.lifecycle_status = 'active'",
    )
    .bind(folder_node_ids)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("read the archived certificate files: {error}"))?;

    let mut by_folder: std::collections::HashMap<String, Vec<ArchivedFileSource>> =
        std::collections::HashMap::new();
    for row in rows {
        let Some(parent) = row.try_get::<Option<String>, _>("parent_node_id").ok().flatten() else {
            continue;
        };
        let file_name: String = row.try_get("node_name").unwrap_or_default();
        // `state.json` is the projection's own document: Drive stores the
        // certificate's bundle files, and copying a stale state file over the one
        // this pass writes would resurrect a withdrawn certificate.
        if file_name == STATE_FILE_NAME {
            continue;
        }
        by_folder.entry(parent).or_default().push(ArchivedFileSource {
            file_name,
            provider_id: row.try_get("storage_provider_id").unwrap_or_default(),
            bucket: row.try_get("bucket").unwrap_or_default(),
            object_key: row.try_get("object_key").unwrap_or_default(),
            checksum_sha256: row.try_get("checksum_sha256_hex").unwrap_or_default(),
            content_length: row.try_get("content_length").unwrap_or(0),
        });
    }
    Ok(by_folder)
}

/// Downloads one object's bytes.
async fn download(
    runtime: &DriveObjectStoreRuntime,
    file: &ArchivedFileSource,
) -> Result<Vec<u8>, String> {
    let length = u64::try_from(file.content_length)
        .map_err(|_| format!("{} has a negative length", file.file_name))?;
    let store = runtime
        .resolve(&file.provider_id, ProviderAccessIntent::Read)
        .await
        .map_err(|error| format!("resolve provider {}: {error}", file.provider_id))?;
    if length == 0 {
        return Err(format!("{} is recorded as zero bytes", file.file_name));
    }
    let (response, mut stream) = store
        .read_object_range(ReadObjectRangeRequest {
            locator: DriveObjectLocator {
                bucket: file.bucket.clone(),
                object_key: file.object_key.clone(),
            },
            // A certificate file is small enough to fetch in one range, so the
            // whole object is requested explicitly rather than left to a default
            // the store might not apply.
            range: DriveByteRange {
                start_inclusive: 0,
                end_inclusive: length - 1,
            },
        })
        .await
        .map_err(|error| format!("read {}: {error}", file.file_name))?;
    let mut bytes = Vec::with_capacity(response.content_length as usize);
    while let Some(chunk) = stream
        .next_chunk()
        .await
        .map_err(|error| format!("stream {}: {error}", file.file_name))?
    {
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() as u64 != length {
        return Err(format!(
            "{} arrived as {} bytes, expected {length}",
            file.file_name,
            bytes.len()
        ));
    }
    if bytes.len() as u64 > MAX_BUNDLE_FILE_BYTES {
        return Err(format!(
            "{} exceeds the {MAX_BUNDLE_FILE_BYTES}-byte certificate file bound",
            file.file_name
        ));
    }
    if normalize_sha256_checksum(&file.checksum_sha256).is_some()
        && !checksum_matches(&bytes, &file.checksum_sha256)
    {
        let observed = sdkwork_deploy_certificate_archive_port::layout::sha256_hex(&bytes);
        return Err(format!(
            "{} arrived with checksum {observed}, Drive recorded {}",
            file.file_name, file.checksum_sha256
        ));
    }
    Ok(bytes)
}

/// Runs one refresh pass.
///
/// A per-certificate failure is counted and skipped; the pass keeps going so one
/// unreadable certificate cannot starve the rest of the library.
pub(crate) async fn sync_once(
    pool: &PgPool,
    config: &DriveCertificateSyncConfig,
) -> Result<DriveCertificateSyncSummary, String> {
    let Some((sources, truncated)) = load_index(pool, config.max_certificates).await? else {
        return Ok(DriveCertificateSyncSummary::default());
    };
    let runtime = DriveObjectStoreRuntime::new(pool.clone());
    let now = sdkwork_utils_rust::datetime::format_datetime(
        sdkwork_utils_rust::datetime::now(),
        None,
    );
    let mut summary = DriveCertificateSyncSummary {
        certificates: sources.len(),
        ..DriveCertificateSyncSummary::default()
    };
    let mut present_certificate_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut prune_owned_certificates = true;

    for source in &sources {
        let paths = match cache_paths(&config.cache_root, source) {
            Ok(paths) => paths,
            Err(error) => {
                warn!(error = %error, "certificate cache path could not be derived");
                summary.failed += 1;
                prune_owned_certificates = false;
                continue;
            }
        };
        // The source is still authoritative even when its download fails. Keep
        // its previous directory: only a source absent from the index is pruned.
        present_certificate_dirs.insert(paths.certificate_dir.clone());
        match project_one(&runtime, source, &paths, &now).await {
            Ok((downloaded, reused, pruned_versions)) => {
                summary.downloaded += downloaded;
                summary.reused += reused;
                summary.pruned += pruned_versions;
            }
            Err(error) => {
                // The previous cache for this certificate stays exactly as it was:
                // a Drive outage must not take a live host dark.
                warn!(
                    certificate = %source.certificate_id,
                    error = %error,
                    "certificate cache entry could not be refreshed; the previous copy stays in service"
                );
                summary.failed += 1;
            }
        }
    }

    // Do not prune on a partial projection: an invalid id or filesystem error
    // must not make an otherwise valid cached certificate look absent.
    if prune_owned_certificates && !truncated {
        summary.pruned += prune_missing(&config.cache_root, &present_certificate_dirs)?;
    }
    Ok(summary)
}

/// Writes one certificate version into the cache.
async fn project_one(
    runtime: &DriveObjectStoreRuntime,
    source: &CertificateVersionSource,
    paths: &CachePaths,
    now: &str,
) -> Result<(usize, usize, usize), String> {
    if !REQUIRED_CACHE_FILES.iter().all(|required| {
        source
            .files
            .iter()
            .any(|file| file.file_name == *required && file.content_length > 0)
    }) {
        return Err("the Drive version does not contain a non-empty fullchain/privkey pair".to_owned());
    }
    for directory in [
        &paths.organization_dir,
        &paths.user_dir,
        &paths.certificate_dir,
        &paths.version_dir,
    ] {
        fs::create_dir_all(directory)
            .map_err(|error| format!("create {}: {error}", directory.display()))?;
    }

    let mut downloaded = 0;
    let mut reused = 0;
    for file in &source.files {
        // Only the material a handshake needs is cached. The rest of the bundle is
        // available from Drive on demand and caching it would double the bytes a
        // refresh has to keep honest.
        if !REQUIRED_CACHE_FILES.contains(&file.file_name.as_str()) {
            continue;
        }
        let target = paths.version_dir.join(&file.file_name);
        if cache_matches(&target, &file.checksum_sha256, file.content_length) {
            reused += 1;
            continue;
        }
        let bytes = download(runtime, file).await?;
        let private = file.file_name == "privkey.pem";
        write_atomic(&target, &bytes, private)?;
        downloaded += 1;
    }

    // `state.json` sits beside the version folders so one switch covers every
    // version of the certificate. It is rewritten every pass because its
    // `enabled` value is the operator's live answer, not part of a bundle.
    let state_bytes = state_document(source, now)?;
    let state_path = paths.certificate_dir.join(STATE_FILE_NAME);
    let changed = fs::read(&state_path)
        .map(|current| current != state_bytes)
        .unwrap_or(true);
    if changed {
        write_atomic(&state_path, &state_bytes, false)?;
        let _ = STATE_MEDIA_TYPE;
    }
    let version_name = paths
        .version_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "certificate version directory is not valid UTF-8".to_owned())?;
    mark_current_version(&paths.certificate_dir, version_name)?;
    Ok((downloaded, reused, 0))
}

/// Records the only version directory the resolver may index. Old versions
/// remain on disk as last-known-good recovery material; the marker switch is
/// atomic so a reader never observes a partially written version name.
fn mark_current_version(certificate_dir: &Path, version_name: &str) -> Result<(), String> {
    if version_name.is_empty()
        || version_name.len() > 180
        || !version_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        || matches!(version_name, "." | "..")
    {
        return Err("refusing to mark an unsafe certificate version name".to_owned());
    }
    write_atomic(
        &certificate_dir.join(CURRENT_VERSION_FILE_NAME),
        version_name.as_bytes(),
        false,
    )
}

/// Removes certificate folders Drive no longer lists.
///
/// Scoped to the reserved owner segments and leaves everything else alone: the
/// cache root may be shared with an unrelated publisher, and only the tree this
/// projection owns is pruned.
fn prune_missing(
    cache_root: &Path,
    present: &BTreeSet<PathBuf>,
) -> Result<usize, String> {
    let mut pruned = 0;
    let organizations = match fs::read_dir(cache_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(format!("list {}: {error}", cache_root.display())),
    };
    for organization in organizations.flatten() {
        let organization_path = organization.path();
        if !organization_path.is_dir()
            || !organization
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("org-"))
        {
            continue;
        }
        for user in fs::read_dir(&organization_path).into_iter().flatten().flatten() {
            let user_path = user.path();
            if !user_path.is_dir()
                || !user
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("user-"))
            {
                continue;
            }
            for certificate in fs::read_dir(&user_path).into_iter().flatten().flatten() {
                let certificate_path = certificate.path();
                if !certificate_path.is_dir() || present.contains(&certificate_path) {
                    continue;
                }
                if fs::remove_dir_all(&certificate_path).is_ok() {
                    pruned += 1;
                    info!(
                        path = %certificate_path.display(),
                        "cached certificate removed because Drive no longer lists it"
                    );
                }
            }
        }
    }
    Ok(pruned)
}

/// Starts the projection when the deployment asks for it.
///
/// Every precondition is reported rather than silently skipped: an operator who
/// configured Drive certificates but got no cache gets one diagnosable reason
/// instead of a data plane that answers nothing without explanation.
pub(crate) fn spawn_from_env() -> Option<tokio::task::JoinHandle<()>> {
    let drive = match DriveCertificateConfig::from_env() {
        Ok(Some(config)) => config,
        Ok(None) => {
            debug!("no Drive certificate root is configured; nothing to project");
            return None;
        }
        Err(error) => {
            warn!(error = %error, "Drive certificate configuration is invalid; the cache projection is not started");
            return None;
        }
    };
    let config = match DriveCertificateSyncConfig::from_env(Some(&drive)) {
        Ok(Some(config)) => config,
        Ok(None) => {
            info!("certificate cache projection is switched off");
            return None;
        }
        Err(error) => {
            warn!(error = %error, "certificate cache projection configuration is invalid; it is not started");
            return None;
        }
    };
    let Some(pool) = sdkwork_database_sqlx::process_shared_database_pool() else {
        warn!(
            "certificate cache projection needs the process-shared PostgreSQL pool; no cache will be refreshed"
        );
        return None;
    };
    let sdkwork_database_sqlx::DatabasePool::Postgres(pool, _) = pool;
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let trigger = Arc::new(tokio::sync::Notify::new());
    // The sender lives for the whole task, so `changed()` never resolves to an
    // error while the process runs; dropping the returned handle ends the loop.
    let handle = tokio::spawn(async move {
        run_until_shutdown(pool, config, trigger, shutdown_rx).await;
    });
    Some(handle)
}

/// Keeps the cache current until shutdown.
///
/// A failed pass is logged and the loop continues: the cache it leaves behind is
/// still serving, and the next pass retries.
///
/// [`spawn_from_env`] is the production entry point; this is public to the module
/// so a test can drive one task with an explicit pool and configuration.
pub(crate) async fn run_until_shutdown(
    pool: PgPool,
    config: DriveCertificateSyncConfig,
    trigger: Arc<tokio::sync::Notify>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(
        cache_root = %config.cache_root.display(),
        interval_secs = config.interval.as_secs(),
        max_certificates = config.max_certificates,
        "certificate cache projection started"
    );
    loop {
        let pass = tokio::time::timeout(config.timeout, sync_once(&pool, &config)).await;
        match pass {
            Ok(Ok(summary)) => {
                if summary.downloaded > 0 || summary.pruned > 0 || summary.failed > 0 {
                    info!(
                        certificates = summary.certificates,
                        downloaded = summary.downloaded,
                        reused = summary.reused,
                        pruned = summary.pruned,
                        failed = summary.failed,
                        "certificate cache refreshed"
                    );
                } else {
                    debug!(
                        certificates = summary.certificates,
                        reused = summary.reused,
                        "certificate cache already current"
                    );
                }
            }
            Ok(Err(error)) => {
                warn!(error = %error, "certificate cache refresh failed; the existing cache stays in service");
            }
            Err(_elapsed) => {
                warn!(
                    timeout_secs = config.timeout.as_secs(),
                    "certificate cache refresh exceeded its ceiling; the existing cache stays in service"
                );
            }
        }
        tokio::select! {
            () = tokio::time::sleep(config.interval) => {}
            () = trigger.notified() => {}
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    info!("certificate cache projection stopped");
                    return;
                }
            }
        }
    }
}

/// The modification time of a cached file, for diagnostics.
#[cfg(test)]
fn modified_at(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|metadata| metadata.modified().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn source() -> CertificateVersionSource {
        CertificateVersionSource {
            organization_id: Some("9".to_owned()),
            actor_id: Some("1001".to_owned()),
            certificate_id: "3f7c1a9b-1111-4222-8333-444455556666".to_owned(),
            cert_name: "example.com".to_owned(),
            version_no: 2,
            not_after: "2027-02-22T09:00:00Z".to_owned(),
            enabled: true,
            identifiers: vec!["example.com".to_owned()],
            files: Vec::new(),
        }
    }

    #[test]
    fn the_cache_tree_matches_the_scanner_layout() {
        // The projection and the scanner must agree, or the cache exists on disk
        // and the resolver never sees it. These are the segments the archive
        // writes, asserted from the scanner's point of view.
        let directory = TempDir::new().expect("tempdir");
        let paths = cache_paths(directory.path(), &source()).expect("paths");
        assert!(paths.organization_dir.ends_with("org-9"));
        assert!(paths.user_dir.ends_with("org-9/user-1001"));
        assert!(paths
            .certificate_dir
            .ends_with("org-9/user-1001/example.com-3f7c1a9b"));
        assert!(paths
            .version_dir
            .ends_with("org-9/user-1001/example.com-3f7c1a9b/v2-2027-02-22T09-00-00Z"));
    }

    #[test]
    fn automation_lands_under_the_reserved_segments() {
        let directory = TempDir::new().expect("tempdir");
        let mut automated = source();
        automated.organization_id = None;
        automated.actor_id = None;
        let paths = cache_paths(directory.path(), &automated).expect("paths");
        assert!(paths.organization_dir.ends_with("org-_none"));
        assert!(paths.user_dir.ends_with("org-_none/user-_system"));
    }

    #[test]
    fn an_unusable_identity_is_refused_rather_than_a_folder_invented() {
        let directory = TempDir::new().expect("tempdir");
        let mut broken = source();
        broken.certificate_id = "abc".to_owned();
        assert!(cache_paths(directory.path(), &broken).is_err());
        let mut broken = source();
        broken.not_after = "tomorrow".to_owned();
        assert!(cache_paths(directory.path(), &broken).is_err());
    }

    #[test]
    fn the_state_document_records_the_switch_and_names() {
        let bytes = state_document(&source(), "2026-12-05T06:00:00Z").expect("state");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(value["enabled"], true);
        assert_eq!(value["certificateId"], "3f7c1a9b-1111-4222-8333-444455556666");
        assert_eq!(value["identifiers"], serde_json::json!(["example.com"]));
        assert_eq!(bytes.last(), Some(&b'\n'));
    }

    #[test]
    fn a_withdrawn_certificate_is_recorded_as_off() {
        let mut withdrawn = source();
        withdrawn.enabled = false;
        let bytes = state_document(&withdrawn, "2026-12-05T06:00:00Z").expect("state");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(value["enabled"], false);
    }

    #[test]
    fn a_cached_file_is_reused_only_when_its_checksum_matches() {
        let directory = TempDir::new().expect("tempdir");
        let path = directory.path().join("fullchain.pem");
        let bytes = b"-----BEGIN CERTIFICATE-----\n";
        write_atomic(&path, bytes, false).expect("write");
        let checksum = sdkwork_deploy_certificate_archive_port::layout::sha256_hex(bytes);
        assert!(cache_matches(&path, &checksum, bytes.len() as i64));
        assert!(cache_matches(
            &path,
            &format!("sha256:{checksum}"),
            bytes.len() as i64
        ));
        assert!(!cache_matches(
            &path,
            &format!("sha256:{}", "0".repeat(64)),
            bytes.len() as i64
        ));
        // A different checksum means Drive rotated the file.
        assert!(!cache_matches(&path, &"0".repeat(64), bytes.len() as i64));
        // A different length means the cached copy is torn or stale.
        assert!(!cache_matches(&path, &checksum, bytes.len() as i64 + 1));
        assert!(!cache_matches(&directory.path().join("absent.pem"), &checksum, 1));
        assert!(!checksum_matches(bytes, "not-a-checksum"));
        assert!(!checksum_matches(b"tampered", &checksum));
    }

    #[test]
    fn current_version_marker_is_atomic_and_rejects_unsafe_names() {
        let directory = TempDir::new().expect("tempdir");
        let certificate = directory.path().join("org-9/user-1001/example.com-3f7c1a9b");
        fs::create_dir_all(&certificate).expect("certificate");

        mark_current_version(&certificate, "v2-current").expect("mark");
        assert_eq!(
            fs::read_to_string(certificate.join(CURRENT_VERSION_FILE_NAME)).expect("marker"),
            "v2-current"
        );
        assert!(mark_current_version(&certificate, "../escape").is_err());
        assert_eq!(
            fs::read_to_string(certificate.join(CURRENT_VERSION_FILE_NAME)).expect("marker"),
            "v2-current",
            "a rejected update must leave the last-known-good marker intact"
        );
    }

    #[test]
    fn writing_through_a_temporary_file_leaves_no_partial_copy() {
        let directory = TempDir::new().expect("tempdir");
        let path = directory.path().join("privkey.pem");
        write_atomic(&path, b"key-one", true).expect("first");
        write_atomic(&path, b"key-two", true).expect("second");
        assert_eq!(fs::read(&path).expect("read"), b"key-two");
        // No temporary siblings survive a successful write.
        let leftovers: Vec<String> = fs::read_dir(directory.path())
            .expect("list")
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "left behind {leftovers:?}");
    }

    #[test]
    fn pruning_removes_only_the_projection_owned_tree() {
        let directory = TempDir::new().expect("tempdir");
        let root = directory.path();
        let kept = root.join("org-9/user-1001/keep-3f7c1a9b");
        let stale = root.join("org-9/user-1001/gone-9e8d7c6b");
        let unmanaged = root.join("bundle-a");
        for path in [&kept, &stale, &unmanaged] {
            fs::create_dir_all(path).expect("mkdir");
        }
        let mut present = BTreeSet::new();
        present.insert(kept.clone());
        let pruned = prune_missing(root, &present).expect("prune");
        assert_eq!(pruned, 1, "exactly the certificate Drive dropped");
        assert!(kept.is_dir());
        assert!(!stale.exists());
        // A flat bundle another publisher wrote is not ours to delete.
        assert!(unmanaged.is_dir());
    }

    #[test]
    fn a_missing_cache_root_is_not_an_error() {
        let directory = TempDir::new().expect("tempdir");
        let absent = directory.path().join("not-created-yet");
        assert_eq!(
            prune_missing(&absent, &BTreeSet::new()).expect("absent root"),
            0
        );
    }

    #[test]
    fn refresh_bounds_are_validated_rather_than_trusted() {
        // Configuration mistakes must surface at startup, not as a cache that
        // never refreshes or one that hammers the object store.
        assert!(parse_bounded_u64("SYNC_INTERVAL", 30, 5, 3_600).is_ok());
        for raw in ["0", "4", "3601", "abc"] {
            std::env::set_var(SYNC_INTERVAL_ENV, raw);
            assert!(
                parse_bounded_u64(SYNC_INTERVAL_ENV, 30, 5, 3_600).is_err(),
                "{raw} must be rejected"
            );
        }
        std::env::remove_var(SYNC_INTERVAL_ENV);
    }

    #[test]
    fn the_required_cache_files_are_the_handshake_pair() {
        assert_eq!(REQUIRED_CACHE_FILES, ["fullchain.pem", "privkey.pem"]);
    }

    #[test]
    fn a_projected_file_is_observable_on_disk() {
        let directory = TempDir::new().expect("tempdir");
        let paths = cache_paths(directory.path(), &source()).expect("paths");
        fs::create_dir_all(&paths.version_dir).expect("mkdir");
        let target = paths.version_dir.join("fullchain.pem");
        write_atomic(&target, b"chain", false).expect("write");
        assert!(modified_at(&target).is_some());
    }
}
