use std::{
    env,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use sdkwork_webserver_contract::RuntimeObservationState;
use sdkwork_webserver_core::{
    load_and_compile_webserver_config_revision,
    runtime_env::web_environment_name,
    website_runtime::{
        CompiledWebsiteRuntimeSet, ProviderResourceReference, WebsiteProviderType,
        WebsiteRuntimeEnvironment, WebsiteRuntimeRegistry, WebsiteRuntimeSetError,
        MAX_WEBSITE_RUNTIME_SET_BYTES,
    },
    ConfigProviderType, ResourceConfig, WebServerConfigError,
};
use sdkwork_webserver_delivery_runtime::{
    probe_website_runtime_set_activation, AppConfigResourceExecutor, AppConfigResourceHandler,
    WebsiteDeliveryExecutor, WebsiteProviderEventInvalidator, WebsiteProviderRegistry,
    WebsiteProviderRegistryError, WebsiteRuntimeActivationProbeError,
    WebsiteRuntimeProviderValidationError, WebsiteRuntimeSetProviderEventReconciler,
    DEFAULT_PROVIDER_BUFFERED_CONTENT_BYTES, DEFAULT_PROVIDER_RESOLUTION_CACHE_ENTRIES,
    MAXIMUM_PROVIDER_RESOLUTION_CACHE_ENTRIES,
};
use sdkwork_webserver_drive_provider::{
    DriveWebsiteProvider, DriveWebsiteSdkClient, FixedDriveWebsiteSdkClientResolver,
    DRIVE_WEBSITE_ROOT_PROVIDER_CONTRACT_VERSION, MAXIMUM_DRIVE_CONTENT_BYTES,
};
use sdkwork_webserver_knowledgebase_provider::{
    FixedKnowledgebaseWikiSdkClientResolver, KnowledgebaseWikiSdkClient,
    KnowledgebaseWikiWebsiteProvider, KNOWLEDGEBASE_WIKI_PROVIDER_CONTRACT_VERSION,
};
use thiserror::Error;
use tokio::{
    sync::{oneshot, watch},
    time::MissedTickBehavior,
};
use url::Url;

use crate::{
    provider_event_ingress::WebsiteProviderEventIngress,
    run_website_data_plane_with_operations_until, run_website_data_plane_with_tls_operations_until,
    website_provider_http_adapter::{
        drive_http_client, knowledgebase_http_client, provider_transport, WebsiteProviderTransport,
    },
    website_runtime_cloud::{
        CloudRuntimeAssignment, CloudRuntimeAssignmentError, CloudRuntimeAssignmentSource,
        CloudRuntimeDelivery,
    },
    website_runtime_recovery::{
        LoadedWebsiteRuntimeSet, WebsiteRuntimeSetRecoveryOpen, WebsiteRuntimeSetRecoveryStore,
    },
    DataPlaneError, DataPlaneOperationsConfig, FileTlsRuntimeConfig, FileTlsRuntimeController,
    FileTlsRuntimeError,
};

pub const WEBSITE_RUNTIME_SET_FILE_ENV: &str = "SDKWORK_WEBSERVER_WEBSITE_RUNTIME_SET_FILE";
pub const WEBSITE_RUNTIME_ASSIGNMENT_SOURCE_ENV: &str =
    "SDKWORK_WEBSERVER_RUNTIME_ASSIGNMENT_SOURCE";
pub const WEB_INTERNAL_API_BASE_URL_ENV: &str = "SDKWORK_WEBSERVER_INTERNAL_API_BASE_URL";
pub const WEB_NODE_TOKEN_FILE_ENV: &str = "SDKWORK_WEBSERVER_NODE_TOKEN_FILE";
/// IAM application access token file for the internal runtime-assignment pull.
pub const WEB_NODE_ACCESS_TOKEN_FILE_ENV: &str = "SDKWORK_WEBSERVER_NODE_ACCESS_TOKEN_FILE";
pub const WEBSITE_NODE_UUID_ENV: &str = "SDKWORK_WEBSERVER_NODE_UUID";
pub const WEBSITE_RUNTIME_ENVIRONMENT_ENV: &str = "SDKWORK_WEBSERVER_WEBSITE_RUNTIME_ENVIRONMENT";
pub const WEBSITE_NODE_VERSION_ENV: &str = "SDKWORK_WEBSERVER_NODE_VERSION";
pub const WEBSITE_RUNTIME_SET_RECOVERY_DIRECTORY_ENV: &str =
    "SDKWORK_WEBSERVER_WEBSITE_RUNTIME_SET_RECOVERY_DIRECTORY";
pub const WEBSITE_RUNTIME_SET_POLL_INTERVAL_MS_ENV: &str =
    "SDKWORK_WEBSERVER_WEBSITE_RUNTIME_SET_POLL_INTERVAL_MS";
pub const WEBSITE_TENANT_SCOPE_HASH_ENV: &str = "SDKWORK_WEBSERVER_WEBSITE_TENANT_SCOPE_HASH";
pub const WEBSITE_PROVIDER_VALIDATION_CONCURRENCY_ENV: &str =
    "SDKWORK_WEBSERVER_WEBSITE_PROVIDER_VALIDATION_CONCURRENCY";
pub const WEBSITE_PROVIDER_BUFFERED_CONTENT_BYTES_ENV: &str =
    "SDKWORK_WEBSERVER_WEBSITE_PROVIDER_BUFFERED_CONTENT_BYTES";
pub const WEBSITE_PROVIDER_RESOLUTION_CACHE_ENTRIES_ENV: &str =
    "SDKWORK_WEBSERVER_WEBSITE_PROVIDER_RESOLUTION_CACHE_ENTRIES";
pub const WEBSITE_PROVIDER_EVENT_CONFIG_FILE_ENV: &str =
    "SDKWORK_WEBSERVER_WEBSITE_PROVIDER_EVENT_CONFIG_FILE";
/// Deployment identity of the Web Node. The in-process provider transports
/// (MODULE_SPEC.md §4.2) scope every sibling read with it; it is required only
/// when a provider runs in-process, because the split-deployment HTTP transport
/// carries the identity in its ingress credential instead.
pub const WEBSITE_TENANT_ID_ENV: &str = "SDKWORK_WEBSERVER_TENANT_ID";
pub const WEBSITE_ORGANIZATION_ID_ENV: &str = "SDKWORK_WEBSERVER_ORGANIZATION_ID";
pub use crate::website_provider_http_adapter::{
    DRIVE_INTERNAL_API_ACCESS_TOKEN_FILE_ENV, DRIVE_INTERNAL_API_BASE_URL_ENV,
    DRIVE_INTERNAL_API_INGRESS_TOKEN_FILE_ENV, DRIVE_PROVIDER_MODE_ENV,
    KNOWLEDGEBASE_INTERNAL_API_ACCESS_TOKEN_FILE_ENV, KNOWLEDGEBASE_INTERNAL_API_BASE_URL_ENV,
    KNOWLEDGEBASE_INTERNAL_API_INGRESS_TOKEN_FILE_ENV, KNOWLEDGEBASE_PROVIDER_MODE_ENV,
};
pub const TLS_RUNTIME_SOURCE_ENV: &str = "SDKWORK_WEBSERVER_TLS_RUNTIME_SOURCE";
/// The data plane's TLS runtime snapshot, shared with the node daemon.
///
/// The daemon derives the served-certificate report's path from this file,
/// so the name is re-exported from the shared runtime environment rather
/// than declared here: two declarations would agree only until one moved.
pub use sdkwork_webserver_core::runtime_env::TLS_RUNTIME_SNAPSHOT_FILE_ENV;
pub const TLS_MATERIAL_ROOT_ENV: &str = "SDKWORK_WEBSERVER_TLS_MATERIAL_ROOT";
pub const TLS_LISTENER_ID_ENV: &str = "SDKWORK_WEBSERVER_TLS_LISTENER_ID";
pub const TLS_RUNTIME_POLL_INTERVAL_MS_ENV: &str = "SDKWORK_WEBSERVER_TLS_RUNTIME_POLL_INTERVAL_MS";
pub const TLS_RUNTIME_RECOVERY_DIRECTORY_ENV: &str =
    "SDKWORK_WEBSERVER_TLS_RUNTIME_RECOVERY_DIRECTORY";

const DEFAULT_RUNTIME_SET_POLL_INTERVAL_MS: u64 = 2_000;
const MINIMUM_RUNTIME_SET_POLL_INTERVAL_MS: u64 = 250;
const MAXIMUM_RUNTIME_SET_POLL_INTERVAL_MS: u64 = 60_000;
const DEFAULT_PROVIDER_VALIDATION_CONCURRENCY: usize = 16;
const MAXIMUM_PROVIDER_VALIDATION_CONCURRENCY: usize = 64;
const MINIMUM_PROVIDER_BUFFERED_CONTENT_BYTES: usize = 16 * 1024 * 1024;
const MAXIMUM_PROVIDER_BUFFERED_CONTENT_BYTES: usize = 2 * 1024 * 1024 * 1024;
const MAXIMUM_INGRESS_TOKEN_FILE_BYTES: u64 = 16 * 1024;
const MAXIMUM_KNOWLEDGEBASE_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum WebsiteDataPlaneBootstrapError {
    #[error(transparent)]
    HostConfig(#[from] WebServerConfigError),
    #[error("website runtime-set source is unavailable or not a regular bounded file")]
    RuntimeSetSource,
    #[error("website runtime-set source changed while it was being read")]
    RuntimeSetSourceChanged,
    #[error("website runtime-set recovery directory is required in staging and production")]
    RuntimeSetRecoveryRequired,
    #[error("website runtime-set recovery state is invalid or unavailable")]
    RuntimeSetRecovery,
    #[error(transparent)]
    RuntimeSet(#[from] WebsiteRuntimeSetError),
    #[error("website runtime-set requires the unavailable {provider_type:?} provider")]
    ProviderUnavailable { provider_type: WebsiteProviderType },
    #[error("website provider registry is invalid: {0}")]
    ProviderRegistry(#[from] WebsiteProviderRegistryError),
    #[error(
        "website runtime-set tenant scope does not match the configured service credential scope"
    )]
    TenantScopeMismatch,
    #[error("website runtime-set provider validation failed: {0}")]
    ProviderValidation(#[from] WebsiteRuntimeProviderValidationError),
    #[error("website runtime-set activation probe failed: {0}")]
    RuntimeActivationProbe(#[from] WebsiteRuntimeActivationProbeError),
    #[error("website provider configuration is invalid: {0}")]
    ProviderConfig(String),
    #[error("website provider event ingress configuration is required")]
    ProviderEventConfigRequired,
    #[error("website provider event ingress failed")]
    ProviderEventIngress,
    #[error("website provider event ingress stopped unexpectedly")]
    ProviderEventIngressStopped,
    #[error("generated Knowledgebase Internal SDK client construction failed")]
    KnowledgebaseSdkClient,
    #[error("generated Drive Internal SDK client construction failed")]
    DriveSdkClient,
    #[error("website runtime assignment source configuration is invalid: {0}")]
    RuntimeAssignmentConfig(String),
    #[error("the current website runtime assignment is terminally rejected")]
    RuntimeAssignmentRejected,
    #[error("website runtime assignment operation failed")]
    RuntimeAssignment,
    #[error(transparent)]
    DataPlane(#[from] DataPlaneError),
    #[error(transparent)]
    TlsRuntime(#[from] FileTlsRuntimeError),
}

impl From<CloudRuntimeAssignmentError> for WebsiteDataPlaneBootstrapError {
    fn from(_error: CloudRuntimeAssignmentError) -> Self {
        Self::RuntimeAssignment
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SourceFingerprint {
    length: u64,
    modified: Option<SystemTime>,
}

struct RuntimeSetWatchContext {
    registry: Arc<WebsiteRuntimeRegistry>,
    path: PathBuf,
    recovery_store: Option<Arc<WebsiteRuntimeSetRecoveryStore>>,
    providers: Arc<WebsiteProviderRegistry>,
    tenant_scope_hash: String,
    validation_concurrency: usize,
    poll_interval: Duration,
}

struct CloudRuntimeSetWatchContext {
    registry: Arc<WebsiteRuntimeRegistry>,
    recovery_store: Option<Arc<WebsiteRuntimeSetRecoveryStore>>,
    providers: Arc<WebsiteProviderRegistry>,
    tenant_scope_hash: String,
    validation_concurrency: usize,
    poll_interval: Duration,
    source: Arc<CloudRuntimeAssignmentSource>,
}

struct ProviderEventIngressBootstrapContext<'a> {
    environment: WebsiteRuntimeEnvironment,
    require_drive: bool,
    require_knowledgebase: bool,
    tenant_scope_hash: &'a str,
    node_uuid: &'a str,
    runtime_registry: Arc<WebsiteRuntimeRegistry>,
    providers: Arc<WebsiteProviderRegistry>,
    validation_concurrency: usize,
    invalidator: Arc<dyn WebsiteProviderEventInvalidator>,
}

enum ConfiguredRuntimeSetSource {
    File {
        path: PathBuf,
    },
    Cloud {
        source: Arc<CloudRuntimeAssignmentSource>,
    },
}

pub async fn run_website_data_plane_from_config_until<F>(
    host_config_path: impl Into<PathBuf>,
    runtime_set_path: Option<PathBuf>,
    operations: Option<DataPlaneOperationsConfig>,
    shutdown: F,
) -> Result<(), WebsiteDataPlaneBootstrapError>
where
    F: Future<Output = ()> + Send,
{
    let host_config = load_and_compile_webserver_config_revision(host_config_path.into())?;
    let tenant_scope_hash = website_tenant_scope_hash()?;
    let configured_source = configured_runtime_set_source(runtime_set_path)?;
    let recovery_open = open_runtime_set_recovery().await?;
    let (recovery_store, recovered, corruption_detected) = match recovery_open {
        Some(WebsiteRuntimeSetRecoveryOpen {
            store,
            recovered,
            corruption_detected,
        }) => (Some(store), recovered, corruption_detected),
        None => (None, None, false),
    };
    if corruption_detected {
        tracing::warn!("website runtime-set recovery ignored a corrupt slot");
    }
    let (initial, fingerprint, mut initial_cloud_delivery, source_available) =
        match &configured_source {
            ConfiguredRuntimeSetSource::File { path } => {
                let source = load_runtime_set(path);
                let source_available = source.is_ok();
                let (initial, fingerprint) =
                    select_initial_runtime_set(source, recovered, &tenant_scope_hash)?;
                (initial, fingerprint, None, source_available)
            }
            ConfiguredRuntimeSetSource::Cloud { source } => {
                let (initial, delivery, source_available) =
                    select_initial_cloud_runtime_set(source, recovered, &tenant_scope_hash).await?;
                (initial, None, delivery, source_available)
            }
        };
    require_runtime_set_recovery(initial.runtime_set().environment(), recovery_store.as_ref())?;
    if !source_available {
        tracing::warn!(
            website_runtime_generation = initial.runtime_set().generation(),
            website_runtime_sha256 = %initial.runtime_set().snapshot_sha256(),
            "website runtime-set restored from node recovery state"
        );
    }
    let runtime_registry = Arc::new(WebsiteRuntimeRegistry::new(
        initial.runtime_set().node_uuid(),
        initial.runtime_set().environment(),
    ));
    let validation_concurrency = provider_validation_concurrency()?;
    let require_knowledgebase = initial
        .runtime_set()
        .uses_provider_type(WebsiteProviderType::Knowledgebase);
    let require_drive = initial
        .runtime_set()
        .uses_provider_type(WebsiteProviderType::Drive);
    let mut providers = WebsiteProviderRegistry::new();
    let knowledgebase = build_knowledgebase_provider(
        &tenant_scope_hash,
        initial.runtime_set().environment(),
        require_knowledgebase,
    )
    .await?;
    let knowledgebase_registered = knowledgebase.is_some();
    if let Some(provider) = knowledgebase {
        providers.register_wiki(WebsiteProviderType::Knowledgebase, provider)?;
    }
    let drive = build_drive_provider(
        &tenant_scope_hash,
        initial.runtime_set().environment(),
        require_drive,
    )
    .await?;
    let drive_registered = drive.is_some();
    if let Some(provider) = drive {
        providers.register_static(WebsiteProviderType::Drive, provider)?;
    }
    let providers = Arc::new(providers);
    if let Some(delivery) = initial_cloud_delivery.as_mut() {
        advance_cloud_observation(
            source_from_config(&configured_source)?,
            &delivery.assignment,
            &mut delivery.latest_observation_state,
            RuntimeObservationState::Received,
        )
        .await?;
    }
    if let Err(error) = providers
        .validate_runtime_set(initial.runtime_set(), validation_concurrency)
        .await
    {
        if let Some(delivery) = initial_cloud_delivery.as_ref() {
            reject_cloud_assignment(
                source_from_config(&configured_source)?,
                &delivery.assignment,
                delivery.latest_observation_state,
                "PROVIDER_VALIDATION_FAILED",
                "runtime-set provider validation failed",
            )
            .await?;
        }
        return Err(WebsiteDataPlaneBootstrapError::ProviderValidation(error));
    }
    if let Some(delivery) = initial_cloud_delivery.as_mut() {
        advance_cloud_observation(
            source_from_config(&configured_source)?,
            &delivery.assignment,
            &mut delivery.latest_observation_state,
            RuntimeObservationState::Validated,
        )
        .await?;
    }
    let activation_probe = match probe_website_runtime_set_activation(
        Arc::clone(initial.runtime_set()),
        Arc::clone(&providers),
        validation_concurrency,
    )
    .await
    {
        Ok(report) => report,
        Err(error) => {
            if let Some(delivery) = initial_cloud_delivery.as_ref() {
                reject_cloud_assignment(
                    source_from_config(&configured_source)?,
                    &delivery.assignment,
                    delivery.latest_observation_state,
                    "ACTIVATION_PROBE_FAILED",
                    "node-local route and content activation probe failed",
                )
                .await?;
            }
            return Err(WebsiteDataPlaneBootstrapError::RuntimeActivationProbe(
                error,
            ));
        }
    };
    tracing::info!(
        website_runtime_generation = initial.runtime_set().generation(),
        activation_probe_bindings = activation_probe.probed_bindings,
        activation_probe_variants = activation_probe.probed_variants,
        activation_probe_routes = activation_probe.probed_routes,
        "website runtime-set passed node-local activation probes"
    );
    let environment = initial.runtime_set().environment();
    let tls_runtime = configured_tls_runtime(environment, initial.runtime_set().node_uuid())?;
    persist_runtime_set(recovery_store.as_ref(), &initial).await?;
    if let Some(delivery) = initial_cloud_delivery.as_mut() {
        advance_cloud_observation(
            source_from_config(&configured_source)?,
            &delivery.assignment,
            &mut delivery.latest_observation_state,
            RuntimeObservationState::Staged,
        )
        .await?;
    }
    if let Err(error) = runtime_registry.activate(Arc::clone(initial.runtime_set())) {
        if let Some(delivery) = initial_cloud_delivery.as_ref() {
            reject_cloud_assignment(
                source_from_config(&configured_source)?,
                &delivery.assignment,
                delivery.latest_observation_state,
                "ACTIVATION_FAILED",
                "runtime-set failed atomic registry activation",
            )
            .await?;
        }
        return Err(WebsiteDataPlaneBootstrapError::RuntimeSet(error));
    }
    if let Some(delivery) = initial_cloud_delivery.as_mut() {
        advance_cloud_observation(
            source_from_config(&configured_source)?,
            &delivery.assignment,
            &mut delivery.latest_observation_state,
            RuntimeObservationState::Active,
        )
        .await?;
    }

    let buffered_content_bytes = provider_buffered_content_bytes()?;
    let resolution_cache_entries = provider_resolution_cache_entries()?;
    let executor = Arc::new(
        WebsiteDeliveryExecutor::with_provider_runtime_limits(
            Arc::clone(&runtime_registry),
            Arc::clone(&providers),
            buffered_content_bytes,
            resolution_cache_entries,
        )
        .map_err(|error| WebsiteDataPlaneBootstrapError::ProviderConfig(error.to_string()))?,
    );
    let provider_event_ingress =
        build_provider_event_ingress(ProviderEventIngressBootstrapContext {
            environment,
            require_drive: drive_registered,
            require_knowledgebase: knowledgebase_registered,
            tenant_scope_hash: &tenant_scope_hash,
            node_uuid: initial.runtime_set().node_uuid(),
            runtime_registry: Arc::clone(&runtime_registry),
            providers: Arc::clone(&providers),
            validation_concurrency,
            invalidator: executor.provider_event_invalidator(),
        })
        .await?;
    let poll_interval = runtime_set_poll_interval()?;
    let (stop_tx, stop_rx) = watch::channel(false);
    let fallback_providers = Arc::clone(&providers);
    let watcher = match configured_source {
        ConfiguredRuntimeSetSource::File { path } => {
            let watcher_context = RuntimeSetWatchContext {
                registry: Arc::clone(&runtime_registry),
                path,
                recovery_store,
                providers,
                tenant_scope_hash,
                validation_concurrency,
                poll_interval,
            };
            tokio::spawn(async move {
                watch_runtime_set(watcher_context, fingerprint, stop_rx).await;
            })
        }
        ConfiguredRuntimeSetSource::Cloud { source } => {
            let watcher_context = CloudRuntimeSetWatchContext {
                registry: Arc::clone(&runtime_registry),
                recovery_store,
                providers,
                tenant_scope_hash,
                validation_concurrency,
                poll_interval,
                source,
            };
            tokio::spawn(async move {
                watch_cloud_runtime_set(watcher_context, stop_rx).await;
            })
        }
    };

    let deploy_fallback = build_deploy_fallback(
        host_config.app().config(),
        fallback_providers,
        initial.runtime_set().node_uuid(),
        environment,
    );
    // 微信验证文件查询与 Deploy 控制面共享同一数据库（standalone 的进程内
    // 形态）；装载一次，数据面的每个监听器经共享槽读取。共享库不可用时
    // 保持未装载：验证文件是窄优先级附加能力，缺位只是没有这个能力，其余
    // 服务不受影响。
    #[cfg(feature = "management")]
    install_verification_file_source();
    // The Drive certificate root is a **cache** of Drive's object storage, not the
    // authority. Nothing else populates it for the control plane's archives, so
    // the projection has to run alongside the data plane or the resolver would
    // scan a directory the control plane never writes to.
    #[cfg(feature = "management")]
    let certificate_cache_sync = crate::data_plane::spawn_certificate_cache_sync();
    let data_plane = async move {
        // Held for the data plane's lifetime: dropping the handle ends the loop,
        // so the projection cannot outlive the listeners that read its cache.
        let _certificate_cache_sync = certificate_cache_sync;
        match tls_runtime {
            Some(tls_runtime) => {
                run_website_data_plane_with_tls_operations_until(
                    host_config.into_app(),
                    executor,
                    deploy_fallback,
                    operations,
                    tls_runtime,
                    shutdown,
                )
                .await
            }
            None => {
                run_website_data_plane_with_operations_until(
                    host_config.into_app(),
                    executor,
                    deploy_fallback,
                    operations,
                    shutdown,
                )
                .await
            }
        }
    };
    let result = run_with_provider_event_ingress(provider_event_ingress, data_plane).await;
    let _ = stop_tx.send(true);
    if let Err(error) = watcher.await {
        tracing::error!(error = %error, "website runtime-set watcher stopped unexpectedly");
    }
    result
}

fn configured_tls_runtime(
    environment: WebsiteRuntimeEnvironment,
    node_uuid: &str,
) -> Result<Option<Arc<FileTlsRuntimeController>>, WebsiteDataPlaneBootstrapError> {
    match optional_env(TLS_RUNTIME_SOURCE_ENV)?.as_deref() {
        None | Some("external") => {
            reject_external_tls_file_options()?;
            Ok(None)
        }
        Some("file") => {
            let snapshot_file = PathBuf::from(required_env(TLS_RUNTIME_SNAPSHOT_FILE_ENV)?);
            let material_root = PathBuf::from(required_env(TLS_MATERIAL_ROOT_ENV)?);
            let listener_id = required_env(TLS_LISTENER_ID_ENV)?;
            validate_opaque_config_id(&listener_id, 64, TLS_LISTENER_ID_ENV)?;
            let poll_interval = tls_runtime_poll_interval()?;
            let recovery_directory =
                optional_env(TLS_RUNTIME_RECOVERY_DIRECTORY_ENV)?.map(PathBuf::from);
            if recovery_directory.is_none()
                && matches!(
                    environment,
                    WebsiteRuntimeEnvironment::Staging | WebsiteRuntimeEnvironment::Production
                )
            {
                return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
                    format!(
                        "{TLS_RUNTIME_RECOVERY_DIRECTORY_ENV} is required for native TLS in staging and production"
                    ),
                ));
            }
            FileTlsRuntimeController::load(FileTlsRuntimeConfig {
                snapshot_file,
                material_root,
                listener_id,
                node_uuid: node_uuid.to_owned(),
                poll_interval,
                recovery_directory,
            })
            .map(Some)
            .map_err(WebsiteDataPlaneBootstrapError::from)
        }
        Some(_) => Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
            format!("{TLS_RUNTIME_SOURCE_ENV} must select external or file"),
        )),
    }
}

fn reject_external_tls_file_options() -> Result<(), WebsiteDataPlaneBootstrapError> {
    for key in [
        TLS_RUNTIME_SNAPSHOT_FILE_ENV,
        TLS_MATERIAL_ROOT_ENV,
        TLS_LISTENER_ID_ENV,
        TLS_RUNTIME_POLL_INTERVAL_MS_ENV,
        TLS_RUNTIME_RECOVERY_DIRECTORY_ENV,
    ] {
        if optional_env(key)?.is_some() {
            return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
                format!("{key} must not be set when {TLS_RUNTIME_SOURCE_ENV}=external"),
            ));
        }
    }
    Ok(())
}

fn tls_runtime_poll_interval() -> Result<Duration, WebsiteDataPlaneBootstrapError> {
    let value = match optional_env(TLS_RUNTIME_POLL_INTERVAL_MS_ENV)? {
        Some(value) => value.parse::<u64>().map_err(|_| {
            WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(format!(
                "{TLS_RUNTIME_POLL_INTERVAL_MS_ENV} must be an integer"
            ))
        })?,
        None => DEFAULT_RUNTIME_SET_POLL_INTERVAL_MS,
    };
    if !(MINIMUM_RUNTIME_SET_POLL_INTERVAL_MS..=MAXIMUM_RUNTIME_SET_POLL_INTERVAL_MS)
        .contains(&value)
    {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
            format!(
                "{TLS_RUNTIME_POLL_INTERVAL_MS_ENV} must be between {MINIMUM_RUNTIME_SET_POLL_INTERVAL_MS} and {MAXIMUM_RUNTIME_SET_POLL_INTERVAL_MS}"
            ),
        ));
    }
    Ok(Duration::from_millis(value))
}

fn configured_runtime_set_source(
    runtime_set_path: Option<PathBuf>,
) -> Result<ConfiguredRuntimeSetSource, WebsiteDataPlaneBootstrapError> {
    let mode = optional_env(WEBSITE_RUNTIME_ASSIGNMENT_SOURCE_ENV)?;
    match mode.as_deref() {
        Some("file") => {
            let path = runtime_set_path.ok_or_else(|| {
                WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(format!(
                    "{WEBSITE_RUNTIME_SET_FILE_ENV} is required for file source mode"
                ))
            })?;
            Ok(ConfiguredRuntimeSetSource::File { path })
        }
        None => runtime_set_path
            .map(|path| ConfiguredRuntimeSetSource::File { path })
            .ok_or_else(|| {
                WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(format!(
                    "{WEBSITE_RUNTIME_ASSIGNMENT_SOURCE_ENV} must select file or cloud"
                ))
            }),
        Some("cloud") => {
            if runtime_set_path.is_some() {
                return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
                    format!("{WEBSITE_RUNTIME_SET_FILE_ENV} must not be set for cloud source mode"),
                ));
            }
            let environment = required_env(WEBSITE_RUNTIME_ENVIRONMENT_ENV)?;
            let parsed_environment = parse_runtime_environment(&environment)?;
            let base_url = validate_base_url(
                &required_env(WEB_INTERNAL_API_BASE_URL_ENV)?,
                parsed_environment,
                WEB_INTERNAL_API_BASE_URL_ENV,
            )?;
            let node_uuid = required_env(WEBSITE_NODE_UUID_ENV)?;
            validate_opaque_config_id(&node_uuid, 64, WEBSITE_NODE_UUID_ENV)?;
            let token_file = required_env(WEB_NODE_TOKEN_FILE_ENV)?;
            let node_token = read_ingress_token(Path::new(&token_file), WEB_NODE_TOKEN_FILE_ENV)?;
            let access_token_file = required_env(WEB_NODE_ACCESS_TOKEN_FILE_ENV)?;
            let access_token = read_ingress_token(
                Path::new(&access_token_file),
                WEB_NODE_ACCESS_TOKEN_FILE_ENV,
            )?;
            let node_version = optional_env(WEBSITE_NODE_VERSION_ENV)?
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
            validate_bounded_config_text(&node_version, 64, WEBSITE_NODE_VERSION_ENV)?;
            Ok(ConfiguredRuntimeSetSource::Cloud {
                source: Arc::new(CloudRuntimeAssignmentSource::new(
                    base_url,
                    node_token,
                    access_token,
                    node_uuid,
                    environment,
                    node_version,
                )?),
            })
        }
        Some(value) => Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
            format!("{WEBSITE_RUNTIME_ASSIGNMENT_SOURCE_ENV} has unsupported value {value}"),
        )),
    }
}

fn source_from_config(
    source: &ConfiguredRuntimeSetSource,
) -> Result<&Arc<CloudRuntimeAssignmentSource>, WebsiteDataPlaneBootstrapError> {
    match source {
        ConfiguredRuntimeSetSource::Cloud { source } => Ok(source),
        ConfiguredRuntimeSetSource::File { .. } => {
            Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
                "cloud assignment metadata cannot be used by file source mode".to_owned(),
            ))
        }
    }
}

fn optional_env(key: &'static str) -> Result<Option<String>, WebsiteDataPlaneBootstrapError> {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value.trim().to_owned())),
        Ok(_) => Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
            format!("{key} must not be blank"),
        )),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(
            WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(format!("{key} must be UTF-8")),
        ),
    }
}

fn required_env(key: &'static str) -> Result<String, WebsiteDataPlaneBootstrapError> {
    optional_env(key)?.ok_or_else(|| {
        WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(format!("{key} is required"))
    })
}

fn parse_runtime_environment(
    value: &str,
) -> Result<WebsiteRuntimeEnvironment, WebsiteDataPlaneBootstrapError> {
    WebsiteRuntimeEnvironment::parse(value).map_err(|_| {
        WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(format!(
            "{WEBSITE_RUNTIME_ENVIRONMENT_ENV} is invalid"
        ))
    })
}

fn validate_opaque_config_id(
    value: &str,
    maximum: usize,
    key: &'static str,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    if value.is_empty()
        || value.len() > maximum
        || !value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'.' | b'_' | b':' | b'-'))
        })
    {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
            format!("{key} must be a bounded opaque identifier"),
        ));
    }
    Ok(())
}

fn validate_bounded_config_text(
    value: &str,
    maximum: usize,
    key: &'static str,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    if value.is_empty()
        || value.len() > maximum
        || value.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(
            format!("{key} is invalid"),
        ));
    }
    Ok(())
}

/// 云源 runtime-set 的装载:≤64MiB 规范化解析 + 双 SHA-256 + 编译是纯 CPU
/// 工作,放阻塞线程池执行(与文件源路径同款处理),避免阻塞 watcher 的异步
/// 工作线程;身份校验只读 assignment 的几个字段,留在异步侧。
async fn load_cloud_runtime_delivery_blocking(
    delivery: &mut CloudRuntimeDelivery,
) -> Result<LoadedWebsiteRuntimeSet, WebsiteDataPlaneBootstrapError> {
    let bytes = delivery
        .runtime_set_bytes
        .take()
        .ok_or(WebsiteDataPlaneBootstrapError::RuntimeSetSource)?;
    let loaded = tokio::task::spawn_blocking(move || LoadedWebsiteRuntimeSet::compile(bytes))
        .await
        .map_err(|_| WebsiteDataPlaneBootstrapError::RuntimeSetSource)??;
    let runtime_set = loaded.runtime_set();
    if runtime_set.node_uuid() != delivery.assignment.node_uuid
        || runtime_set.environment().as_str() != delivery.assignment.environment
        || runtime_set.generation().to_string() != delivery.assignment.generation
        || runtime_set.snapshot_uuid() != delivery.assignment.snapshot_uuid
        || runtime_set.snapshot_sha256() != delivery.assignment.snapshot_sha256
    {
        return Err(CloudRuntimeAssignmentError::Response.into());
    }
    Ok(loaded)
}

#[allow(dead_code)]
fn load_cloud_runtime_delivery(
    delivery: &mut CloudRuntimeDelivery,
) -> Result<LoadedWebsiteRuntimeSet, WebsiteDataPlaneBootstrapError> {
    let bytes = delivery
        .runtime_set_bytes
        .take()
        .ok_or(WebsiteDataPlaneBootstrapError::RuntimeSetSource)?;
    let loaded = LoadedWebsiteRuntimeSet::compile(bytes)?;
    let runtime_set = loaded.runtime_set();
    if runtime_set.node_uuid() != delivery.assignment.node_uuid
        || runtime_set.environment().as_str() != delivery.assignment.environment
        || runtime_set.generation().to_string() != delivery.assignment.generation
        || runtime_set.snapshot_uuid() != delivery.assignment.snapshot_uuid
        || runtime_set.snapshot_sha256() != delivery.assignment.snapshot_sha256
    {
        return Err(CloudRuntimeAssignmentError::Response.into());
    }
    Ok(loaded)
}

fn validate_cloud_runtime_scope(
    loaded: &LoadedWebsiteRuntimeSet,
    source: &CloudRuntimeAssignmentSource,
    tenant_scope_hash: &str,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    if loaded.runtime_set().node_uuid() != source.node_uuid()
        || loaded.runtime_set().environment().as_str() != source.environment()
    {
        return Err(CloudRuntimeAssignmentError::Response.into());
    }
    validate_runtime_set_tenant_scope(loaded.runtime_set(), tenant_scope_hash)
}

async fn select_initial_cloud_runtime_set(
    source: &CloudRuntimeAssignmentSource,
    recovered: Option<LoadedWebsiteRuntimeSet>,
    tenant_scope_hash: &str,
) -> Result<
    (LoadedWebsiteRuntimeSet, Option<CloudRuntimeDelivery>, bool),
    WebsiteDataPlaneBootstrapError,
> {
    if let Some(recovered) = recovered {
        validate_cloud_runtime_scope(&recovered, source, tenant_scope_hash)?;
        return Ok((recovered, None, false));
    }

    let mut delivery = source.pull(None, None).await?;
    if delivery.latest_observation_state == Some(RuntimeObservationState::Rejected) {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentRejected);
    }
    let initial = match load_cloud_runtime_delivery_blocking(&mut delivery).await {
        Ok(initial) => initial,
        Err(error) => {
            reject_cloud_assignment(
                source,
                &delivery.assignment,
                delivery.latest_observation_state,
                "INVALID_RUNTIME_SET",
                "runtime-set failed canonical compilation",
            )
            .await?;
            return Err(error);
        }
    };
    if let Err(error) = validate_cloud_runtime_scope(&initial, source, tenant_scope_hash) {
        reject_cloud_assignment(
            source,
            &delivery.assignment,
            delivery.latest_observation_state,
            "SCOPE_MISMATCH",
            "runtime-set scope does not match this Web Node",
        )
        .await?;
        return Err(error);
    }
    Ok((initial, Some(delivery), true))
}

async fn advance_cloud_observation(
    source: &CloudRuntimeAssignmentSource,
    assignment: &CloudRuntimeAssignment,
    current: &mut Option<RuntimeObservationState>,
    target: RuntimeObservationState,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    if *current == Some(RuntimeObservationState::Rejected) {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentRejected);
    }
    while current.is_none_or(|state| state.rank() < target.rank()) {
        let next = match current {
            None => RuntimeObservationState::Received,
            Some(RuntimeObservationState::Received) => RuntimeObservationState::Validated,
            Some(RuntimeObservationState::Validated) => RuntimeObservationState::Staged,
            Some(RuntimeObservationState::Staged) => RuntimeObservationState::Active,
            Some(RuntimeObservationState::Active) => break,
            Some(RuntimeObservationState::Rejected) => {
                return Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentRejected)
            }
        };
        if next.rank() > target.rank() {
            break;
        }
        source.observe(assignment, next, None, None).await?;
        *current = Some(next);
    }
    Ok(())
}

async fn reject_cloud_assignment(
    source: &CloudRuntimeAssignmentSource,
    assignment: &CloudRuntimeAssignment,
    mut current: Option<RuntimeObservationState>,
    reason_code: &str,
    detail: &str,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    if matches!(
        current,
        Some(RuntimeObservationState::Active | RuntimeObservationState::Rejected)
    ) {
        return Ok(());
    }
    if current.is_none() {
        source
            .observe(assignment, RuntimeObservationState::Received, None, None)
            .await?;
        current = Some(RuntimeObservationState::Received);
    }
    if current.is_some() {
        source
            .observe(
                assignment,
                RuntimeObservationState::Rejected,
                Some(reason_code),
                Some(detail),
            )
            .await?;
    }
    Ok(())
}

async fn build_provider_event_ingress(
    context: ProviderEventIngressBootstrapContext<'_>,
) -> Result<Option<WebsiteProviderEventIngress>, WebsiteDataPlaneBootstrapError> {
    let config_path = match env::var(WEBSITE_PROVIDER_EVENT_CONFIG_FILE_ENV) {
        Ok(value) if !value.trim().is_empty() => Some(PathBuf::from(value.trim())),
        Ok(_) => {
            return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{WEBSITE_PROVIDER_EVENT_CONFIG_FILE_ENV} must not be blank"
            )))
        }
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => {
            return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{WEBSITE_PROVIDER_EVENT_CONFIG_FILE_ENV} must be UTF-8"
            )))
        }
    };
    let Some(config_path) = config_path else {
        if (context.require_drive || context.require_knowledgebase)
            && matches!(
                context.environment,
                WebsiteRuntimeEnvironment::Staging | WebsiteRuntimeEnvironment::Production
            )
        {
            return Err(WebsiteDataPlaneBootstrapError::ProviderEventConfigRequired);
        }
        return Ok(None);
    };
    let reconciler = Arc::new(WebsiteRuntimeSetProviderEventReconciler::new(
        context.runtime_registry,
        context.providers,
        context.validation_concurrency,
    ));
    WebsiteProviderEventIngress::bind_from_file(
        &config_path,
        context.tenant_scope_hash,
        context.node_uuid,
        context.require_drive,
        context.require_knowledgebase,
        context.invalidator,
        reconciler,
    )
    .await
    .map(Some)
    .map_err(|_| WebsiteDataPlaneBootstrapError::ProviderEventIngress)
}

async fn run_with_provider_event_ingress<F>(
    ingress: Option<WebsiteProviderEventIngress>,
    data_plane: F,
) -> Result<(), WebsiteDataPlaneBootstrapError>
where
    F: Future<Output = Result<(), DataPlaneError>> + Send,
{
    let Some(ingress) = ingress else {
        return data_plane
            .await
            .map_err(WebsiteDataPlaneBootstrapError::from);
    };
    let (stop_tx, stop_rx) = oneshot::channel();
    let ingress = ingress.run_until(async move {
        let _ = stop_rx.await;
    });
    tokio::pin!(data_plane);
    tokio::pin!(ingress);
    tokio::select! {
        data_plane_result = &mut data_plane => {
            let _ = stop_tx.send(());
            ingress
                .await
                .map_err(|_| WebsiteDataPlaneBootstrapError::ProviderEventIngress)?;
            data_plane_result.map_err(WebsiteDataPlaneBootstrapError::from)
        }
        ingress_result = &mut ingress => {
            match ingress_result {
                Ok(()) => Err(WebsiteDataPlaneBootstrapError::ProviderEventIngressStopped),
                Err(_) => Err(WebsiteDataPlaneBootstrapError::ProviderEventIngress),
            }
        }
    }
}

async fn build_knowledgebase_provider(
    tenant_scope_hash: &str,
    environment: WebsiteRuntimeEnvironment,
    required: bool,
) -> Result<Option<Arc<KnowledgebaseWikiWebsiteProvider>>, WebsiteDataPlaneBootstrapError> {
    // MODULE_SPEC.md §4.2: in-process is the default; the Internal API is an
    // explicit split-deployment opt-in whose endpoints are validated here, at
    // startup, never at the first request.
    let transport = provider_transport(KNOWLEDGEBASE_PROVIDER_MODE_ENV)
        .map_err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig)?;
    let client: Arc<dyn KnowledgebaseWikiSdkClient> = match transport {
        WebsiteProviderTransport::Http => {
            let config = ProviderSdkConfig::from_env(
                environment,
                required,
                WebsiteProviderType::Knowledgebase,
                KNOWLEDGEBASE_INTERNAL_API_BASE_URL_ENV,
                KNOWLEDGEBASE_INTERNAL_API_INGRESS_TOKEN_FILE_ENV,
                KNOWLEDGEBASE_INTERNAL_API_ACCESS_TOKEN_FILE_ENV,
            )?;
            let Some(config) = config else {
                return Ok(None);
            };
            knowledgebase_http_client(
                &config.base_url,
                config.ingress_token,
                config.access_token,
                MAXIMUM_KNOWLEDGEBASE_RESPONSE_BYTES,
            )
            .map_err(WebsiteDataPlaneBootstrapError::ProviderConfig)?
        }
        WebsiteProviderTransport::InProcess => {
            if !required {
                return Ok(None);
            }
            in_process_knowledgebase_transport().await?
        }
    };
    let resolver = Arc::new(
        FixedKnowledgebaseWikiSdkClientResolver::new(tenant_scope_hash, client)
            .map_err(WebsiteDataPlaneBootstrapError::ProviderConfig)?,
    );
    Ok(Some(Arc::new(KnowledgebaseWikiWebsiteProvider::new(
        resolver,
    ))))
}

async fn build_drive_provider(
    tenant_scope_hash: &str,
    environment: WebsiteRuntimeEnvironment,
    required: bool,
) -> Result<Option<Arc<DriveWebsiteProvider>>, WebsiteDataPlaneBootstrapError> {
    let transport = provider_transport(DRIVE_PROVIDER_MODE_ENV)
        .map_err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig)?;
    let client: Arc<dyn DriveWebsiteSdkClient> = match transport {
        WebsiteProviderTransport::Http => {
            let config = ProviderSdkConfig::from_env(
                environment,
                required,
                WebsiteProviderType::Drive,
                DRIVE_INTERNAL_API_BASE_URL_ENV,
                DRIVE_INTERNAL_API_INGRESS_TOKEN_FILE_ENV,
                DRIVE_INTERNAL_API_ACCESS_TOKEN_FILE_ENV,
            )?;
            let Some(config) = config else {
                return Ok(None);
            };
            drive_http_client(
                &config.base_url,
                config.ingress_token,
                config.access_token,
                MAXIMUM_DRIVE_CONTENT_BYTES,
            )
            .map_err(WebsiteDataPlaneBootstrapError::ProviderConfig)?
        }
        WebsiteProviderTransport::InProcess => {
            if !required {
                return Ok(None);
            }
            in_process_drive_transport().await?
        }
    };
    let resolver = Arc::new(
        FixedDriveWebsiteSdkClientResolver::new(tenant_scope_hash, client)
            .map_err(WebsiteDataPlaneBootstrapError::ProviderConfig)?,
    );
    // Local delivery cache (DRIVE_SPEC.md §17): binds when
    // SDKWORK_DRIVE_WEBSITE_CACHE_* is configured (containers set the shared
    // /opt/deploy/drive root); otherwise pure streaming behavior is kept.
    let cache = sdkwork_webserver_drive_provider::DriveContentCache::from_env();
    Ok(Some(Arc::new(DriveWebsiteProvider::with_cache(
        resolver, cache,
    ))))
}

/// The in-process Drive transport reads the shared PostgreSQL pool, so a
/// split-deployment composition (no database in this process) must select the
/// explicit HTTP opt-in instead of silently degrading.
#[cfg(feature = "management")]
async fn in_process_drive_transport(
) -> Result<Arc<dyn DriveWebsiteSdkClient>, WebsiteDataPlaneBootstrapError> {
    let pool = in_process_pg_pool()?;
    let tenant_id = in_process_identity(WEBSITE_TENANT_ID_ENV)?;
    Ok(sdkwork_webserver_drive_provider::in_process_drive_client(
        pool, tenant_id,
    ))
}

#[cfg(not(feature = "management"))]
async fn in_process_drive_transport(
) -> Result<Arc<dyn DriveWebsiteSdkClient>, WebsiteDataPlaneBootstrapError> {
    Err(in_process_transport_requires_management())
}

#[cfg(feature = "management")]
async fn in_process_knowledgebase_transport(
) -> Result<Arc<dyn KnowledgebaseWikiSdkClient>, WebsiteDataPlaneBootstrapError> {
    let pool = in_process_pg_pool()?;
    let tenant_id = in_process_identity(WEBSITE_TENANT_ID_ENV)?;
    let organization_id = in_process_identity(WEBSITE_ORGANIZATION_ID_ENV)?;
    let compatibility_pool = in_process_compatibility_pool().await?;
    Ok(
        sdkwork_webserver_knowledgebase_provider::in_process_knowledgebase_wiki_client(
            pool,
            compatibility_pool,
            tenant_id.parse::<u64>().map_err(|_| {
                WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                    "{WEBSITE_TENANT_ID_ENV} is outside the unsigned range"
                ))
            })?,
            organization_id.parse::<u64>().map_err(|_| {
                WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                    "{WEBSITE_ORGANIZATION_ID_ENV} is outside the unsigned range"
                ))
            })?,
        ),
    )
}

#[cfg(not(feature = "management"))]
async fn in_process_knowledgebase_transport(
) -> Result<Arc<dyn KnowledgebaseWikiSdkClient>, WebsiteDataPlaneBootstrapError> {
    Err(in_process_transport_requires_management())
}

#[cfg(feature = "management")]
fn in_process_pg_pool() -> Result<sqlx::PgPool, WebsiteDataPlaneBootstrapError> {
    let pool = sdkwork_database_sqlx::process_shared_database_pool().ok_or_else(|| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(
            "in-process provider transport requires the process-shared PostgreSQL pool; \
             a split deployment must opt in with SDKWORK_WEBSERVER_DRIVE_PROVIDER_MODE=http \
             (or SDKWORK_WEBSERVER_KNOWLEDGEBASE_PROVIDER_MODE=http)"
                .to_owned(),
        )
    })?;
    pool.as_postgres().cloned().ok_or_else(|| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(
            "in-process provider transport requires a PostgreSQL pool".to_owned(),
        )
    })
}

/// The Knowledgebase persistence port is `sqlx::AnyPool`-typed, so the database
/// framework's reserved compatibility pool is the only bounded way to reach it
/// without opening an unbudgeted second pool (MODULE_SPEC.md §4.2.7).
#[cfg(feature = "management")]
async fn in_process_compatibility_pool() -> Result<sqlx::AnyPool, WebsiteDataPlaneBootstrapError> {
    let pool = sdkwork_database_sqlx::process_shared_database_pool().ok_or_else(|| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(
            "in-process Knowledgebase transport requires the process-shared PostgreSQL pool"
                .to_owned(),
        )
    })?;
    let config = pool.config().clone();
    sdkwork_database_sqlx::create_any_pool_from_config(config)
        .await
        .map_err(|error| {
            WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "in-process Knowledgebase transport requires the reserved compatibility pool \
                 (SDKWORK_DATABASE_TEMPORARY_ANY_POOL_EXCEPTION=true and \
                 SDKWORK_DATABASE_TEMPORARY_DRIVER_POOL_COUNT>=1), or an explicit \
                 SDKWORK_WEBSERVER_KNOWLEDGEBASE_PROVIDER_MODE=http opt-in: {error}"
            ))
        })
}

#[cfg(not(feature = "management"))]
fn in_process_transport_requires_management() -> WebsiteDataPlaneBootstrapError {
    WebsiteDataPlaneBootstrapError::ProviderConfig(
        "in-process provider transport requires the management composition".to_owned(),
    )
}

/// Deployment identity for in-process sibling reads. Validated at startup; a
/// provider request never falls back to a default tenant.
#[cfg(feature = "management")]
fn in_process_identity(key: &'static str) -> Result<String, WebsiteDataPlaneBootstrapError> {
    let value = required_env(key)?;
    let parsed = value.parse::<i64>().map_err(|_| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(format!("{key} must be an int64"))
    })?;
    if parsed < 1 || parsed.to_string() != value {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{key} must be a canonical positive int64"
        )));
    }
    Ok(value)
}

/// Assembles the provider executor for `drive` and `knowledgebase` resources
/// declared directly in the application Web Server configuration.
///
/// Returns `Ok(None)` when the configuration references no provider-backed
/// resource, so a local-only configuration never introduces provider
/// environment requirements. When provider resources exist, the bootstrap
/// fails closed: the tenant scope hash and provider SDK environment must be
/// configured, every referenced resource must validate against its provider
/// within the configured provider timeout, and any mismatch aborts startup.
pub(crate) async fn build_app_config_provider_executor(
    app: &sdkwork_webserver_core::CompiledWebServerApp,
) -> Result<Option<Arc<AppConfigResourceExecutor>>, WebsiteDataPlaneBootstrapError> {
    let mut requires_drive = false;
    let mut requires_knowledgebase = false;
    for resource in app.provider_resources() {
        match resource.provider_type().expect("provider-backed resource") {
            ConfigProviderType::Drive => requires_drive = true,
            ConfigProviderType::Knowledgebase => requires_knowledgebase = true,
        }
    }
    if !requires_drive && !requires_knowledgebase {
        return Ok(None);
    }

    let tenant_scope_hash = website_tenant_scope_hash()?;
    let environment = app_config_runtime_environment()?;
    let mut registry = WebsiteProviderRegistry::new();
    if requires_drive {
        let provider = build_drive_provider(&tenant_scope_hash, environment, true)
            .await?
            .expect("required drive provider is configured");
        registry.register_static(WebsiteProviderType::Drive, provider)?;
    }
    if requires_knowledgebase {
        let provider = build_knowledgebase_provider(&tenant_scope_hash, environment, true)
            .await?
            .expect("required knowledgebase provider is configured");
        registry.register_wiki(WebsiteProviderType::Knowledgebase, provider)?;
    }

    let executor = AppConfigResourceExecutor::new(
        Arc::new(registry),
        app.config().app_key.clone(),
        tenant_scope_hash,
    )
    .map_err(|error| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "provider executor configuration is invalid: {error}"
        ))
    })?;
    let provider_timeout_ms = app.config().limits.provider_timeout_ms;
    for resource in app.provider_resources() {
        let (handler, provider_type, contract_version) = match resource {
            ResourceConfig::Drive { .. } => (
                AppConfigResourceHandler::Static,
                WebsiteProviderType::Drive,
                DRIVE_WEBSITE_ROOT_PROVIDER_CONTRACT_VERSION,
            ),
            ResourceConfig::Knowledgebase { .. } => (
                AppConfigResourceHandler::Wiki,
                WebsiteProviderType::Knowledgebase,
                KNOWLEDGEBASE_WIKI_PROVIDER_CONTRACT_VERSION,
            ),
            _ => continue,
        };
        let provider_reference = ProviderResourceReference {
            provider_type,
            provider_resource_uuid: resource
                .provider_resource_uuid()
                .expect("provider-backed resource uuid")
                .to_owned(),
            provider_contract_version: contract_version.to_owned(),
        };
        executor
            .validate_resource(
                resource.id(),
                &provider_reference,
                handler,
                provider_timeout_ms,
            )
            .await
            .inspect_err(|_error| {
                tracing::error!(
                    resource_id = resource.id(),
                    provider_type = ?provider_type,
                    "provider-backed application resource validation failed"
                );
            })?;
    }
    Ok(Some(Arc::new(executor)))
}

fn app_config_runtime_environment(
) -> Result<WebsiteRuntimeEnvironment, WebsiteDataPlaneBootstrapError> {
    let name = web_environment_name();
    WebsiteRuntimeEnvironment::parse_with_aliases(&name).map_err(|_| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "SDKWORK_WEBSERVER_ENVIRONMENT is invalid: {name}"
        ))
    })
}

struct ProviderSdkConfig {
    base_url: String,
    ingress_token: String,
    /// IAM application access token scoping this machine caller.
    access_token: String,
}

impl ProviderSdkConfig {
    fn from_env(
        environment: WebsiteRuntimeEnvironment,
        required: bool,
        provider_type: WebsiteProviderType,
        base_url_key: &'static str,
        token_file_key: &'static str,
        access_token_file_key: &'static str,
    ) -> Result<Option<Self>, WebsiteDataPlaneBootstrapError> {
        let base_url = env::var(base_url_key).ok();
        let token_file = env::var(token_file_key).ok();
        match (base_url, token_file) {
            (None, None) if !required => Ok(None),
            (None, None) => {
                Err(WebsiteDataPlaneBootstrapError::ProviderUnavailable { provider_type })
            }
            (Some(base_url), Some(token_file)) => {
                let access_token_file = required_env(access_token_file_key)?;
                Ok(Some(Self {
                    base_url: validate_base_url(&base_url, environment, base_url_key)?,
                    ingress_token: read_ingress_token(
                        Path::new(token_file.trim()),
                        token_file_key,
                    )?,
                    access_token: read_ingress_token(
                        Path::new(access_token_file.trim()),
                        access_token_file_key,
                    )?,
                }))
            }
            _ => Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{base_url_key} and {token_file_key} must be configured together"
            ))),
        }
    }
}

fn validate_base_url(
    value: &str,
    environment: WebsiteRuntimeEnvironment,
    config_key: &str,
) -> Result<String, WebsiteDataPlaneBootstrapError> {
    let value = value.trim();
    let parsed = Url::parse(value).map_err(|_| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} must be an absolute HTTP(S) URL"
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/"
    {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} must be an absolute credential-free HTTP(S) origin"
        )));
    }
    if matches!(
        environment,
        WebsiteRuntimeEnvironment::Staging | WebsiteRuntimeEnvironment::Production
    ) && parsed.scheme() != "https"
    {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} must use HTTPS in staging and production"
        )));
    }
    Ok(value.trim_end_matches('/').to_owned())
}

fn read_ingress_token(
    path: &Path,
    config_key: &str,
) -> Result<String, WebsiteDataPlaneBootstrapError> {
    if path.as_os_str().is_empty() {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} must not be blank"
        )));
    }
    let metadata = std::fs::metadata(path).map_err(|_| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} must reference a readable secret file"
        ))
    })?;
    if !metadata.is_file()
        || metadata.len() < 16
        || metadata.len() > MAXIMUM_INGRESS_TOKEN_FILE_BYTES
    {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} must reference a non-empty bounded secret file"
        )));
    }
    validate_secret_file_permissions(&metadata, config_key)?;
    let token = std::fs::read_to_string(path).map_err(|_| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} must reference a UTF-8 secret file"
        ))
    })?;
    if token.len() < 16 || token.len() > 4_096 || token.chars().any(char::is_whitespace) {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{config_key} contains an invalid ingress token"
        )));
    }
    Ok(token)
}

/// Rejects secret files that group or other users can read or write. On Unix
/// the mode must not expose any group/other bits, so `0600` is accepted and
/// `0644` is not; `0660`/`0664` are likewise rejected. Windows ACLs are not
/// checked.
fn validate_secret_file_permissions(
    metadata: &std::fs::Metadata,
    config_key: &str,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{config_key} must not be readable or writable by group or other users (mode {mode:o})"
            )));
        }
    }
    let _ = (metadata, config_key);
    Ok(())
}

fn runtime_set_poll_interval() -> Result<Duration, WebsiteDataPlaneBootstrapError> {
    let value = match env::var(WEBSITE_RUNTIME_SET_POLL_INTERVAL_MS_ENV) {
        Ok(value) => value.trim().parse::<u64>().map_err(|_| {
            WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{WEBSITE_RUNTIME_SET_POLL_INTERVAL_MS_ENV} must be an integer"
            ))
        })?,
        Err(_) => DEFAULT_RUNTIME_SET_POLL_INTERVAL_MS,
    };
    if !(MINIMUM_RUNTIME_SET_POLL_INTERVAL_MS..=MAXIMUM_RUNTIME_SET_POLL_INTERVAL_MS)
        .contains(&value)
    {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{WEBSITE_RUNTIME_SET_POLL_INTERVAL_MS_ENV} must be between {MINIMUM_RUNTIME_SET_POLL_INTERVAL_MS} and {MAXIMUM_RUNTIME_SET_POLL_INTERVAL_MS}"
        )));
    }
    Ok(Duration::from_millis(value))
}

fn website_tenant_scope_hash() -> Result<String, WebsiteDataPlaneBootstrapError> {
    let value = env::var(WEBSITE_TENANT_SCOPE_HASH_ENV).map_err(|_| {
        WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{WEBSITE_TENANT_SCOPE_HASH_ENV} is required"
        ))
    })?;
    parse_tenant_scope_hash(&value)
}

fn parse_tenant_scope_hash(value: &str) -> Result<String, WebsiteDataPlaneBootstrapError> {
    let value = value.trim();
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{WEBSITE_TENANT_SCOPE_HASH_ENV} must be a 64-character lowercase hexadecimal digest"
        )));
    }
    Ok(value.to_owned())
}

fn provider_validation_concurrency() -> Result<usize, WebsiteDataPlaneBootstrapError> {
    let value = match env::var(WEBSITE_PROVIDER_VALIDATION_CONCURRENCY_ENV) {
        Ok(value) => value.trim().parse::<usize>().map_err(|_| {
            WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{WEBSITE_PROVIDER_VALIDATION_CONCURRENCY_ENV} must be an integer"
            ))
        })?,
        Err(_) => DEFAULT_PROVIDER_VALIDATION_CONCURRENCY,
    };
    if !(1..=MAXIMUM_PROVIDER_VALIDATION_CONCURRENCY).contains(&value) {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{WEBSITE_PROVIDER_VALIDATION_CONCURRENCY_ENV} must be between 1 and {MAXIMUM_PROVIDER_VALIDATION_CONCURRENCY}"
        )));
    }
    Ok(value)
}

fn provider_buffered_content_bytes() -> Result<usize, WebsiteDataPlaneBootstrapError> {
    match env::var(WEBSITE_PROVIDER_BUFFERED_CONTENT_BYTES_ENV) {
        Ok(value) => parse_provider_buffered_content_bytes(Some(&value)),
        Err(env::VarError::NotPresent) => parse_provider_buffered_content_bytes(None),
        Err(env::VarError::NotUnicode(_)) => Err(WebsiteDataPlaneBootstrapError::ProviderConfig(
            format!("{WEBSITE_PROVIDER_BUFFERED_CONTENT_BYTES_ENV} must be UTF-8"),
        )),
    }
}

fn parse_provider_buffered_content_bytes(
    value: Option<&str>,
) -> Result<usize, WebsiteDataPlaneBootstrapError> {
    let value = match value {
        Some(value) => value.trim().parse::<usize>().map_err(|_| {
            WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{WEBSITE_PROVIDER_BUFFERED_CONTENT_BYTES_ENV} must be an integer"
            ))
        })?,
        None => DEFAULT_PROVIDER_BUFFERED_CONTENT_BYTES,
    };
    if !(MINIMUM_PROVIDER_BUFFERED_CONTENT_BYTES..=MAXIMUM_PROVIDER_BUFFERED_CONTENT_BYTES)
        .contains(&value)
    {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{WEBSITE_PROVIDER_BUFFERED_CONTENT_BYTES_ENV} must be between {MINIMUM_PROVIDER_BUFFERED_CONTENT_BYTES} and {MAXIMUM_PROVIDER_BUFFERED_CONTENT_BYTES} bytes"
        )));
    }
    Ok(value)
}

fn provider_resolution_cache_entries() -> Result<usize, WebsiteDataPlaneBootstrapError> {
    match env::var(WEBSITE_PROVIDER_RESOLUTION_CACHE_ENTRIES_ENV) {
        Ok(value) => parse_provider_resolution_cache_entries(Some(&value)),
        Err(env::VarError::NotPresent) => parse_provider_resolution_cache_entries(None),
        Err(env::VarError::NotUnicode(_)) => Err(WebsiteDataPlaneBootstrapError::ProviderConfig(
            format!("{WEBSITE_PROVIDER_RESOLUTION_CACHE_ENTRIES_ENV} must be UTF-8"),
        )),
    }
}

fn parse_provider_resolution_cache_entries(
    value: Option<&str>,
) -> Result<usize, WebsiteDataPlaneBootstrapError> {
    let value = match value {
        Some(value) => value.trim().parse::<usize>().map_err(|_| {
            WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
                "{WEBSITE_PROVIDER_RESOLUTION_CACHE_ENTRIES_ENV} must be an integer"
            ))
        })?,
        None => DEFAULT_PROVIDER_RESOLUTION_CACHE_ENTRIES,
    };
    if !(1..=MAXIMUM_PROVIDER_RESOLUTION_CACHE_ENTRIES).contains(&value) {
        return Err(WebsiteDataPlaneBootstrapError::ProviderConfig(format!(
            "{WEBSITE_PROVIDER_RESOLUTION_CACHE_ENTRIES_ENV} must be between 1 and {MAXIMUM_PROVIDER_RESOLUTION_CACHE_ENTRIES} entries"
        )));
    }
    Ok(value)
}

fn validate_runtime_set_tenant_scope(
    runtime_set: &CompiledWebsiteRuntimeSet,
    tenant_scope_hash: &str,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    if !runtime_set.is_empty_or_single_tenant_scope(tenant_scope_hash) {
        return Err(WebsiteDataPlaneBootstrapError::TenantScopeMismatch);
    }
    Ok(())
}

fn runtime_set_recovery_directory() -> Result<Option<PathBuf>, WebsiteDataPlaneBootstrapError> {
    match env::var(WEBSITE_RUNTIME_SET_RECOVERY_DIRECTORY_ENV) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(PathBuf::from(value.trim()))),
        Ok(_) => Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecovery),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecovery)
        }
    }
}

async fn open_runtime_set_recovery(
) -> Result<Option<WebsiteRuntimeSetRecoveryOpen>, WebsiteDataPlaneBootstrapError> {
    let Some(directory) = runtime_set_recovery_directory()? else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || WebsiteRuntimeSetRecoveryStore::open(directory))
        .await
        .map_err(|_| WebsiteDataPlaneBootstrapError::RuntimeSetRecovery)?
        .map(Some)
        .map_err(|_| WebsiteDataPlaneBootstrapError::RuntimeSetRecovery)
}

fn require_runtime_set_recovery(
    environment: WebsiteRuntimeEnvironment,
    store: Option<&Arc<WebsiteRuntimeSetRecoveryStore>>,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    if store.is_none()
        && matches!(
            environment,
            WebsiteRuntimeEnvironment::Staging | WebsiteRuntimeEnvironment::Production
        )
    {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecoveryRequired);
    }
    Ok(())
}

fn select_initial_runtime_set(
    source: Result<(LoadedWebsiteRuntimeSet, SourceFingerprint), WebsiteDataPlaneBootstrapError>,
    recovered: Option<LoadedWebsiteRuntimeSet>,
    tenant_scope_hash: &str,
) -> Result<(LoadedWebsiteRuntimeSet, Option<SourceFingerprint>), WebsiteDataPlaneBootstrapError> {
    if let Ok((source, _)) = source.as_ref() {
        validate_runtime_set_tenant_scope(source.runtime_set(), tenant_scope_hash)?;
    }
    if let Some(recovered) = recovered.as_ref() {
        validate_runtime_set_tenant_scope(recovered.runtime_set(), tenant_scope_hash)?;
    }
    match (source, recovered) {
        (Ok((source, fingerprint)), Some(recovered)) => {
            if source.runtime_set().node_uuid() != recovered.runtime_set().node_uuid()
                || source.runtime_set().environment() != recovered.runtime_set().environment()
            {
                return Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecovery);
            }
            match source
                .runtime_set()
                .generation()
                .cmp(&recovered.runtime_set().generation())
            {
                std::cmp::Ordering::Greater => Ok((source, Some(fingerprint))),
                std::cmp::Ordering::Less => Ok((recovered, Some(fingerprint))),
                std::cmp::Ordering::Equal
                    if source.runtime_set().snapshot_sha256()
                        == recovered.runtime_set().snapshot_sha256() =>
                {
                    Ok((source, Some(fingerprint)))
                }
                std::cmp::Ordering::Equal => {
                    Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecovery)
                }
            }
        }
        (Ok((source, fingerprint)), None) => Ok((source, Some(fingerprint))),
        (Err(_), Some(recovered)) => Ok((recovered, None)),
        (Err(error), None) => Err(error),
    }
}

async fn persist_runtime_set(
    store: Option<&Arc<WebsiteRuntimeSetRecoveryStore>>,
    candidate: &LoadedWebsiteRuntimeSet,
) -> Result<(), WebsiteDataPlaneBootstrapError> {
    let Some(store) = store else {
        return Ok(());
    };
    store
        .persist(candidate)
        .await
        .map(|_| ())
        .map_err(|_| WebsiteDataPlaneBootstrapError::RuntimeSetRecovery)
}

fn load_runtime_set(
    path: &Path,
) -> Result<(LoadedWebsiteRuntimeSet, SourceFingerprint), WebsiteDataPlaneBootstrapError> {
    let before = source_fingerprint(path)?;
    let bytes =
        std::fs::read(path).map_err(|_| WebsiteDataPlaneBootstrapError::RuntimeSetSource)?;
    let after = source_fingerprint(path)?;
    if before != after || bytes.len() as u64 != after.length {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeSetSourceChanged);
    }
    Ok((LoadedWebsiteRuntimeSet::compile(bytes)?, after))
}

fn source_fingerprint(path: &Path) -> Result<SourceFingerprint, WebsiteDataPlaneBootstrapError> {
    let metadata =
        std::fs::metadata(path).map_err(|_| WebsiteDataPlaneBootstrapError::RuntimeSetSource)?;
    if !metadata.is_file()
        || metadata.len() > u64::try_from(MAX_WEBSITE_RUNTIME_SET_BYTES).unwrap_or(u64::MAX)
    {
        return Err(WebsiteDataPlaneBootstrapError::RuntimeSetSource);
    }
    Ok(SourceFingerprint {
        length: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

async fn watch_runtime_set(
    context: RuntimeSetWatchContext,
    mut observed: Option<SourceFingerprint>,
    mut stop: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(context.poll_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_error = None;
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
            _ = ticker.tick() => {
                let fingerprint = match source_fingerprint(&context.path) {
                    Ok(fingerprint) if Some(fingerprint) == observed => continue,
                    Ok(fingerprint) => fingerprint,
                    Err(error) => {
                        log_watcher_error_once(&mut last_error, &error);
                        continue;
                    }
                };
                observed = Some(fingerprint);
                let candidate_path = context.path.clone();
                let loaded = tokio::task::spawn_blocking(move || load_runtime_set(&candidate_path)).await;
                let (candidate, stable_fingerprint) = match loaded {
                    Ok(Ok((candidate, stable_fingerprint))) => {
                        observed = Some(stable_fingerprint);
                        (candidate, stable_fingerprint)
                    }
                    Ok(Err(error)) => {
                        log_watcher_error_once(&mut last_error, &error);
                        continue;
                    }
                    Err(_) => {
                        observed = None;
                        let error = WebsiteDataPlaneBootstrapError::RuntimeSetSource;
                        log_watcher_error_once(&mut last_error, &error);
                        continue;
                    }
                };
                if let Err(error) = validate_runtime_set_tenant_scope(
                    candidate.runtime_set(),
                    &context.tenant_scope_hash,
                ) {
                    log_watcher_error_once(&mut last_error, &error);
                    continue;
                }
                if let Err(error) = context.providers
                    .validate_runtime_set(candidate.runtime_set(), context.validation_concurrency)
                    .await
                {
                    observed = None;
                    log_watcher_error_once(
                        &mut last_error,
                        &WebsiteDataPlaneBootstrapError::ProviderValidation(error),
                    );
                    continue;
                }
                if let Err(error) = probe_website_runtime_set_activation(
                    Arc::clone(candidate.runtime_set()),
                    Arc::clone(&context.providers),
                    context.validation_concurrency,
                ).await {
                    observed = None;
                    log_watcher_error_once(
                        &mut last_error,
                        &WebsiteDataPlaneBootstrapError::RuntimeActivationProbe(error),
                    );
                    continue;
                }
                if let Err(error) = persist_runtime_set(
                    context.recovery_store.as_ref(),
                    &candidate,
                ).await {
                    observed = None;
                    log_watcher_error_once(&mut last_error, &error);
                    continue;
                }
                match context.registry.activate(Arc::clone(candidate.runtime_set())) {
                    Ok(report) => {
                        observed = Some(stable_fingerprint);
                        last_error = None;
                        if report.changed {
                            tracing::info!(
                                website_runtime_generation = report.generation,
                                website_runtime_sha256 = %report.snapshot_sha256,
                                "website runtime-set activated"
                            );
                        }
                    }
                    Err(error) => {
                        log_watcher_error_once(
                            &mut last_error,
                            &WebsiteDataPlaneBootstrapError::RuntimeSet(error),
                        );
                    }
                }
            }
        }
    }
}

async fn watch_cloud_runtime_set(
    context: CloudRuntimeSetWatchContext,
    mut stop: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(context.poll_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_error = None;
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
            _ = ticker.tick() => {
                let current = context.registry.current();
                let generation = current.as_ref().map(|runtime_set| runtime_set.generation().to_string());
                let snapshot_sha256 = current.as_ref().map(|runtime_set| runtime_set.snapshot_sha256().to_owned());
                let mut delivery = match context.source
                    .pull(generation.as_deref(), snapshot_sha256.as_deref())
                    .await
                {
                    Ok(delivery) => delivery,
                    Err(error) => {
                        log_watcher_error_once(
                            &mut last_error,
                            &WebsiteDataPlaneBootstrapError::from(error),
                        );
                        continue;
                    }
                };
                if delivery.latest_observation_state == Some(RuntimeObservationState::Rejected) {
                    log_watcher_error_once(
                        &mut last_error,
                        &WebsiteDataPlaneBootstrapError::RuntimeAssignmentRejected,
                    );
                    continue;
                }
                if delivery.unchanged {
                    match delivery.latest_observation_state {
                        Some(RuntimeObservationState::Active) => {
                            last_error = None;
                            continue;
                        }
                        Some(RuntimeObservationState::Staged) => {
                            let Some(current) = current else {
                                log_watcher_error_once(
                                    &mut last_error,
                                    &WebsiteDataPlaneBootstrapError::RuntimeAssignment,
                                );
                                continue;
                            };
                            if let Err(error) = probe_website_runtime_set_activation(
                                current,
                                Arc::clone(&context.providers),
                                context.validation_concurrency,
                            ).await {
                                let probe_error = WebsiteDataPlaneBootstrapError::RuntimeActivationProbe(error);
                                if let Err(observation_error) = reject_cloud_assignment(
                                    &context.source,
                                    &delivery.assignment,
                                    delivery.latest_observation_state,
                                    "ACTIVATION_PROBE_FAILED",
                                    "node-local route and content activation probe failed",
                                ).await {
                                    log_watcher_error_once(&mut last_error, &observation_error);
                                } else {
                                    log_watcher_error_once(&mut last_error, &probe_error);
                                }
                                continue;
                            }
                            if let Err(error) = context.source
                                .observe(
                                    &delivery.assignment,
                                    RuntimeObservationState::Active,
                                    None,
                                    None,
                                )
                                .await
                            {
                                log_watcher_error_once(
                                    &mut last_error,
                                    &WebsiteDataPlaneBootstrapError::from(error),
                                );
                                continue;
                            }
                            last_error = None;
                            continue;
                        }
                        _ => {
                            delivery = match context.source.pull(None, None).await {
                                Ok(delivery) => delivery,
                                Err(error) => {
                                    log_watcher_error_once(
                                        &mut last_error,
                                        &WebsiteDataPlaneBootstrapError::from(error),
                                    );
                                    continue;
                                }
                            };
                        }
                    }
                }

                let candidate = match load_cloud_runtime_delivery_blocking(&mut delivery).await {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        if let Err(observation_error) = reject_cloud_assignment(
                            &context.source,
                            &delivery.assignment,
                            delivery.latest_observation_state,
                            "INVALID_RUNTIME_SET",
                            "runtime-set failed canonical compilation",
                        ).await {
                            log_watcher_error_once(&mut last_error, &observation_error);
                        } else {
                            log_watcher_error_once(&mut last_error, &error);
                        }
                        continue;
                    }
                };
                if let Err(error) = validate_cloud_runtime_scope(
                    &candidate,
                    &context.source,
                    &context.tenant_scope_hash,
                ) {
                    if let Err(observation_error) = reject_cloud_assignment(
                        &context.source,
                        &delivery.assignment,
                        delivery.latest_observation_state,
                        "SCOPE_MISMATCH",
                        "runtime-set scope does not match this Web Node",
                    ).await {
                        log_watcher_error_once(&mut last_error, &observation_error);
                    } else {
                        log_watcher_error_once(&mut last_error, &error);
                    }
                    continue;
                }
                if let Err(error) = advance_cloud_observation(
                    &context.source,
                    &delivery.assignment,
                    &mut delivery.latest_observation_state,
                    RuntimeObservationState::Received,
                ).await {
                    log_watcher_error_once(&mut last_error, &error);
                    continue;
                }
                if let Err(error) = context.providers
                    .validate_runtime_set(candidate.runtime_set(), context.validation_concurrency)
                    .await
                {
                    let provider_error = WebsiteDataPlaneBootstrapError::ProviderValidation(error);
                    if let Err(observation_error) = reject_cloud_assignment(
                        &context.source,
                        &delivery.assignment,
                        delivery.latest_observation_state,
                        "PROVIDER_VALIDATION_FAILED",
                        "runtime-set provider validation failed",
                    ).await {
                        log_watcher_error_once(&mut last_error, &observation_error);
                    } else {
                        log_watcher_error_once(&mut last_error, &provider_error);
                    }
                    continue;
                }
                if let Err(error) = advance_cloud_observation(
                    &context.source,
                    &delivery.assignment,
                    &mut delivery.latest_observation_state,
                    RuntimeObservationState::Validated,
                ).await {
                    log_watcher_error_once(&mut last_error, &error);
                    continue;
                }
                if let Err(error) = probe_website_runtime_set_activation(
                    Arc::clone(candidate.runtime_set()),
                    Arc::clone(&context.providers),
                    context.validation_concurrency,
                ).await {
                    let probe_error = WebsiteDataPlaneBootstrapError::RuntimeActivationProbe(error);
                    if let Err(observation_error) = reject_cloud_assignment(
                        &context.source,
                        &delivery.assignment,
                        delivery.latest_observation_state,
                        "ACTIVATION_PROBE_FAILED",
                        "node-local route and content activation probe failed",
                    ).await {
                        log_watcher_error_once(&mut last_error, &observation_error);
                    } else {
                        log_watcher_error_once(&mut last_error, &probe_error);
                    }
                    continue;
                }
                if let Err(error) = persist_runtime_set(
                    context.recovery_store.as_ref(),
                    &candidate,
                ).await {
                    log_watcher_error_once(&mut last_error, &error);
                    continue;
                }
                if let Err(error) = advance_cloud_observation(
                    &context.source,
                    &delivery.assignment,
                    &mut delivery.latest_observation_state,
                    RuntimeObservationState::Staged,
                ).await {
                    log_watcher_error_once(&mut last_error, &error);
                    continue;
                }
                let report = match context.registry.activate(Arc::clone(candidate.runtime_set())) {
                    Ok(report) => report,
                    Err(error) => {
                        let activation_error = WebsiteDataPlaneBootstrapError::RuntimeSet(error);
                        if let Err(observation_error) = reject_cloud_assignment(
                            &context.source,
                            &delivery.assignment,
                            delivery.latest_observation_state,
                            "ACTIVATION_FAILED",
                            "runtime-set failed atomic registry activation",
                        ).await {
                            log_watcher_error_once(&mut last_error, &observation_error);
                        } else {
                            log_watcher_error_once(&mut last_error, &activation_error);
                        }
                        continue;
                    }
                };
                if let Err(error) = advance_cloud_observation(
                    &context.source,
                    &delivery.assignment,
                    &mut delivery.latest_observation_state,
                    RuntimeObservationState::Active,
                ).await {
                    log_watcher_error_once(&mut last_error, &error);
                    continue;
                }
                last_error = None;
                if report.changed {
                    tracing::info!(
                        website_runtime_generation = report.generation,
                        website_runtime_sha256 = %report.snapshot_sha256,
                        "cloud website runtime-set activated"
                    );
                }
            }
        }
    }
}

fn log_watcher_error_once(last_error: &mut Option<String>, error: &WebsiteDataPlaneBootstrapError) {
    let classification = watcher_error_class(error);
    if last_error.as_deref() == Some(classification) {
        return;
    }
    tracing::warn!(
        reason = classification,
        "website runtime-set update rejected"
    );
    *last_error = Some(classification.to_owned());
}

fn watcher_error_class(error: &WebsiteDataPlaneBootstrapError) -> &'static str {
    match error {
        WebsiteDataPlaneBootstrapError::RuntimeSetSource => "source-unavailable",
        WebsiteDataPlaneBootstrapError::RuntimeSetSourceChanged => "source-changed-during-read",
        WebsiteDataPlaneBootstrapError::RuntimeSetRecoveryRequired => "recovery-required",
        WebsiteDataPlaneBootstrapError::RuntimeSetRecovery => "recovery-invalid",
        WebsiteDataPlaneBootstrapError::RuntimeSet(_) => "snapshot-invalid",
        WebsiteDataPlaneBootstrapError::ProviderUnavailable { .. } => "provider-unavailable",
        WebsiteDataPlaneBootstrapError::TenantScopeMismatch => "tenant-scope-mismatch",
        WebsiteDataPlaneBootstrapError::ProviderValidation(_) => "provider-validation-failed",
        WebsiteDataPlaneBootstrapError::RuntimeActivationProbe(_) => "activation-probe-failed",
        WebsiteDataPlaneBootstrapError::RuntimeAssignmentConfig(_) => {
            "runtime-assignment-config-invalid"
        }
        WebsiteDataPlaneBootstrapError::RuntimeAssignmentRejected => "runtime-assignment-rejected",
        WebsiteDataPlaneBootstrapError::RuntimeAssignment => "runtime-assignment-unavailable",
        _ => "bootstrap-contract-invalid",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    use async_trait::async_trait;
    use axum::{http::StatusCode, routing::any, Json, Router};
    use sdkwork_webserver_contract::provider::{
        OpenWebsiteContentRequest, OpenedWebsiteContent, ResolveWebsiteStaticPathRequest,
        ResolvedWebsiteContent, ValidateWebsiteResourceRequest, ValidatedWebsiteResource,
        WebsiteContentMetadata, WebsiteContentResolution, WebsiteProviderContentHandle,
        WebsiteProviderError, WebsiteProviderErrorKind, WebsiteProviderResult,
        WebsiteResourceProvider, WebsiteStaticContentProvider,
    };
    use sdkwork_webserver_core::website_runtime::{
        website_runtime_descriptor_sha256, website_runtime_set_snapshot_sha256,
        WebsiteProviderType, WebsiteRuntimeDescriptor, WebsiteRuntimeSetSnapshot,
    };
    use serde_json::{json, Value};

    #[test]
    fn provider_buffered_content_budget_is_bounded_and_has_a_safe_default() {
        assert_eq!(
            parse_provider_buffered_content_bytes(None).unwrap(),
            DEFAULT_PROVIDER_BUFFERED_CONTENT_BYTES
        );
        assert_eq!(
            parse_provider_buffered_content_bytes(Some("268435456")).unwrap(),
            268_435_456
        );
        for value in ["", "not-a-number", "16777215", "2147483649"] {
            assert!(parse_provider_buffered_content_bytes(Some(value)).is_err());
        }
    }

    #[test]
    fn provider_resolution_cache_capacity_is_bounded_and_has_a_safe_default() {
        assert_eq!(
            parse_provider_resolution_cache_entries(None).unwrap(),
            DEFAULT_PROVIDER_RESOLUTION_CACHE_ENTRIES
        );
        assert_eq!(
            parse_provider_resolution_cache_entries(Some("16384")).unwrap(),
            16_384
        );
        for value in ["", "not-a-number", "0", "1048577"] {
            assert!(parse_provider_resolution_cache_entries(Some(value)).is_err());
        }
    }

    use super::*;

    #[test]
    fn knowledgebase_base_url_is_credential_free_and_https_in_production() {
        assert_eq!(
            validate_base_url(
                "https://knowledgebase.internal.example/",
                WebsiteRuntimeEnvironment::Production,
                KNOWLEDGEBASE_INTERNAL_API_BASE_URL_ENV,
            )
            .unwrap(),
            "https://knowledgebase.internal.example"
        );
        for invalid in [
            "http://knowledgebase.internal.example",
            "https://user:secret@knowledgebase.internal.example",
            "https://knowledgebase.internal.example/path",
            "https://knowledgebase.internal.example?token=secret",
        ] {
            assert!(
                validate_base_url(
                    invalid,
                    WebsiteRuntimeEnvironment::Production,
                    KNOWLEDGEBASE_INTERNAL_API_BASE_URL_ENV,
                )
                .is_err(),
                "{invalid} must fail"
            );
        }
        assert!(validate_base_url(
            "http://127.0.0.1:3801",
            WebsiteRuntimeEnvironment::Development,
            DRIVE_INTERNAL_API_BASE_URL_ENV,
        )
        .is_ok());
    }

    #[test]
    fn secret_file_reader_rejects_blank_whitespace_and_oversize_values() {
        let root = tempfile::tempdir().unwrap();
        let token = root.path().join("token");
        // The reader rejects any file a group or other user can reach, so the
        // fixture must be owner-only. Leaving the mode to the ambient umask
        // makes this test pass under a restrictive login umask and fail on a
        // stock CI runner (which creates 0644 files), so set it explicitly
        // after each write.
        std::fs::write(&token, "0123456789abcdef").unwrap();
        restrict_to_owner(&token);
        assert_eq!(
            read_ingress_token(&token, DRIVE_INTERNAL_API_INGRESS_TOKEN_FILE_ENV).unwrap(),
            "0123456789abcdef"
        );
        std::fs::write(&token, "0123456789abcde f").unwrap();
        restrict_to_owner(&token);
        assert!(read_ingress_token(&token, DRIVE_INTERNAL_API_INGRESS_TOKEN_FILE_ENV).is_err());
        std::fs::write(
            &token,
            vec![b'x'; MAXIMUM_INGRESS_TOKEN_FILE_BYTES as usize + 1],
        )
        .unwrap();
        restrict_to_owner(&token);
        assert!(read_ingress_token(&token, DRIVE_INTERNAL_API_INGRESS_TOKEN_FILE_ENV).is_err());
    }

    /// Restricts a file to its owner, matching the production secret-file
    /// contract. `std::fs::write` keeps an existing file's mode but creates a
    /// new one from the ambient umask, so this has to run after every write.
    fn restrict_to_owner(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    #[test]
    fn tenant_scope_hash_is_exact_lowercase_sha256_shape() {
        let expected = "a".repeat(64);
        assert_eq!(parse_tenant_scope_hash(&expected).unwrap(), expected);
        for invalid in [
            "a".repeat(63),
            "A".repeat(64),
            "g".repeat(64),
            format!("{} ", "a".repeat(63)),
        ] {
            assert!(parse_tenant_scope_hash(&invalid).is_err());
        }
    }

    #[test]
    fn startup_prefers_newer_recovery_and_uses_it_when_source_is_unavailable() {
        let tenant_scope_hash = "1".repeat(64);
        let source = LoadedWebsiteRuntimeSet::compile(runtime_set(
            1,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "source",
        ))
        .unwrap();
        let recovered = LoadedWebsiteRuntimeSet::compile(runtime_set(
            2,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "recovered",
        ))
        .unwrap();
        let fingerprint = SourceFingerprint {
            length: 1,
            modified: None,
        };
        let (selected, observed) = select_initial_runtime_set(
            Ok((source, fingerprint)),
            Some(recovered),
            &tenant_scope_hash,
        )
        .unwrap();
        assert_eq!(selected.runtime_set().generation(), 2);
        assert_eq!(observed, Some(fingerprint));

        let recovered = LoadedWebsiteRuntimeSet::compile(runtime_set(
            3,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "restart",
        ))
        .unwrap();
        let (selected, observed) = select_initial_runtime_set(
            Err(WebsiteDataPlaneBootstrapError::RuntimeSetSource),
            Some(recovered),
            &tenant_scope_hash,
        )
        .unwrap();
        assert_eq!(selected.runtime_set().generation(), 3);
        assert_eq!(observed, None);
    }

    #[test]
    fn startup_rejects_recovery_conflicts_and_cross_scope_snapshots() {
        let tenant_scope_hash = "1".repeat(64);
        let fingerprint = SourceFingerprint {
            length: 1,
            modified: None,
        };
        let source = LoadedWebsiteRuntimeSet::compile(runtime_set(
            7,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "source",
        ))
        .unwrap();
        let conflict = LoadedWebsiteRuntimeSet::compile(runtime_set(
            7,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "conflict",
        ))
        .unwrap();
        assert!(matches!(
            select_initial_runtime_set(
                Ok((source, fingerprint)),
                Some(conflict),
                &tenant_scope_hash,
            ),
            Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecovery)
        ));

        let source = LoadedWebsiteRuntimeSet::compile(runtime_set(
            8,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "source",
        ))
        .unwrap();
        let cross_scope = LoadedWebsiteRuntimeSet::compile(runtime_set(
            9,
            "node-0002",
            WebsiteRuntimeEnvironment::Production,
            "cross-scope",
        ))
        .unwrap();
        assert!(matches!(
            select_initial_runtime_set(
                Ok((source, fingerprint)),
                Some(cross_scope),
                &tenant_scope_hash,
            ),
            Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecovery)
        ));
    }

    #[test]
    fn durable_recovery_is_required_in_staging_and_production() {
        assert!(matches!(
            require_runtime_set_recovery(WebsiteRuntimeEnvironment::Production, None),
            Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecoveryRequired)
        ));
        assert!(matches!(
            require_runtime_set_recovery(WebsiteRuntimeEnvironment::Staging, None),
            Err(WebsiteDataPlaneBootstrapError::RuntimeSetRecoveryRequired)
        ));
        assert!(require_runtime_set_recovery(WebsiteRuntimeEnvironment::Development, None).is_ok());
        assert!(require_runtime_set_recovery(WebsiteRuntimeEnvironment::Test, None).is_ok());
    }

    #[tokio::test]
    async fn cloud_startup_uses_valid_recovery_and_requires_control_plane_on_first_start() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let handler_count = Arc::clone(&request_count);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move || {
                let handler_count = Arc::clone(&handler_count);
                async move {
                    handler_count.fetch_add(1, Ordering::SeqCst);
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let source = CloudRuntimeAssignmentSource::new(
            format!("http://{address}"),
            "node-token-7".to_owned(),
            "node-access-token-7".to_owned(),
            "node-0001".to_owned(),
            "production".to_owned(),
            "1.2.3".to_owned(),
        )
        .unwrap();
        let tenant_scope_hash = "1".repeat(64);
        let recovered = LoadedWebsiteRuntimeSet::compile(runtime_set(
            7,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "recovered",
        ))
        .unwrap();

        let (selected, delivery, source_available) =
            select_initial_cloud_runtime_set(&source, Some(recovered), &tenant_scope_hash)
                .await
                .unwrap();
        assert_eq!(selected.runtime_set().generation(), 7);
        assert!(delivery.is_none());
        assert!(!source_available);
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        let wrong_node = LoadedWebsiteRuntimeSet::compile(runtime_set(
            8,
            "node-0002",
            WebsiteRuntimeEnvironment::Production,
            "wrong-node",
        ))
        .unwrap();
        assert!(matches!(
            select_initial_cloud_runtime_set(&source, Some(wrong_node), &tenant_scope_hash,).await,
            Err(WebsiteDataPlaneBootstrapError::RuntimeAssignment)
        ));
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        assert!(matches!(
            select_initial_cloud_runtime_set(&source, None, &tenant_scope_hash).await,
            Err(WebsiteDataPlaneBootstrapError::RuntimeAssignment)
        ));
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn cloud_observation_resume_reports_only_missing_phases() {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let handler_observed = Arc::clone(&observed);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |Json(body): Json<Value>| {
                let handler_observed = Arc::clone(&handler_observed);
                async move {
                    let state = body
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap()
                        .to_owned();
                    handler_observed.lock().unwrap().push(state.clone());
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "code": 0,
                            "message": "success",
                            "data": {"item": {
                                "observationUuid": format!("observation-{state}"),
                                "tenantId": "7",
                                "assignmentUuid": "assignment-7",
                                "nodeUuid": "node-0001",
                                "environment": "production",
                                "generation": "7",
                                "snapshotUuid": "snapshot-7",
                                "snapshotSha256": "a".repeat(64),
                                "state": state,
                                "nodeVersion": "1.2.3",
                                "observedAt": "2026-07-22T00:00:00Z"
                            }},
                            "traceId": "trace-observation",
                            "timestamp": "2026-07-22T00:00:01Z"
                        })),
                    )
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let source = CloudRuntimeAssignmentSource::new(
            format!("http://{address}"),
            "node-token-7".to_owned(),
            "node-access-token-7".to_owned(),
            "node-0001".to_owned(),
            "production".to_owned(),
            "1.2.3".to_owned(),
        )
        .unwrap();
        let assignment = CloudRuntimeAssignment {
            node_uuid: "node-0001".to_owned(),
            environment: "production".to_owned(),
            generation: "7".to_owned(),
            snapshot_uuid: "snapshot-7".to_owned(),
            snapshot_sha256: "a".repeat(64),
        };

        let mut current = Some(RuntimeObservationState::Validated);
        advance_cloud_observation(
            &source,
            &assignment,
            &mut current,
            RuntimeObservationState::Active,
        )
        .await
        .unwrap();
        assert_eq!(current, Some(RuntimeObservationState::Active));
        assert_eq!(observed.lock().unwrap().as_slice(), ["STAGED", "ACTIVE"]);

        observed.lock().unwrap().clear();
        let mut current = Some(RuntimeObservationState::Staged);
        advance_cloud_observation(
            &source,
            &assignment,
            &mut current,
            RuntimeObservationState::Active,
        )
        .await
        .unwrap();
        assert_eq!(observed.lock().unwrap().as_slice(), ["ACTIVE"]);

        observed.lock().unwrap().clear();
        let mut current = Some(RuntimeObservationState::Rejected);
        assert!(matches!(
            advance_cloud_observation(
                &source,
                &assignment,
                &mut current,
                RuntimeObservationState::Active,
            )
            .await,
            Err(WebsiteDataPlaneBootstrapError::RuntimeAssignmentRejected)
        ));
        assert!(observed.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn watcher_retains_last_known_good_and_recovers_on_a_new_generation() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("runtime-set.json");
        std::fs::write(&source, empty_runtime_set(1)).unwrap();
        let (initial, fingerprint) = load_runtime_set(&source).unwrap();
        let recovery_directory = root.path().join("recovery");
        let recovery = WebsiteRuntimeSetRecoveryStore::open(&recovery_directory)
            .unwrap()
            .store;
        let registry = Arc::new(WebsiteRuntimeRegistry::new(
            initial.runtime_set().node_uuid(),
            initial.runtime_set().environment(),
        ));
        registry
            .activate(Arc::clone(initial.runtime_set()))
            .unwrap();
        recovery.persist(&initial).await.unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let watcher_registry = registry.clone();
        let watcher_source = source.clone();
        let watcher = tokio::spawn(async move {
            watch_runtime_set(
                RuntimeSetWatchContext {
                    registry: watcher_registry,
                    path: watcher_source,
                    recovery_store: Some(recovery),
                    providers: Arc::new(WebsiteProviderRegistry::new()),
                    tenant_scope_hash: "1".repeat(64),
                    validation_concurrency: 1,
                    poll_interval: Duration::from_millis(10),
                },
                Some(fingerprint),
                stop_rx,
            )
            .await;
        });

        std::fs::write(&source, b"not-json").unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(registry.current().unwrap().generation(), 1);

        std::fs::write(&source, empty_runtime_set(2)).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if registry.current().unwrap().generation() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        stop_tx.send(true).unwrap();
        watcher.await.unwrap();
        assert_eq!(
            WebsiteRuntimeSetRecoveryStore::open(recovery_directory)
                .unwrap()
                .recovered
                .unwrap()
                .runtime_set()
                .generation(),
            2
        );
    }

    struct FlakyStaticProvider {
        validations: AtomicUsize,
    }

    #[async_trait]
    impl WebsiteResourceProvider for FlakyStaticProvider {
        fn maximum_content_bytes(&self) -> u64 {
            1024
        }

        async fn validate_resource(
            &self,
            request: &ValidateWebsiteResourceRequest,
        ) -> WebsiteProviderResult<ValidatedWebsiteResource> {
            if self.validations.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(WebsiteProviderError::new(
                    WebsiteProviderErrorKind::Unavailable,
                ));
            }
            Ok(ValidatedWebsiteResource {
                provider_resource_uuid: request.provider.provider_resource_uuid.clone(),
                provider_generation: "2".to_owned(),
                public_generation: "2".to_owned(),
                capabilities: request.required_capabilities.clone(),
            })
        }
    }

    #[async_trait]
    impl WebsiteStaticContentProvider for FlakyStaticProvider {
        async fn resolve_static_path(
            &self,
            _request: &ResolveWebsiteStaticPathRequest,
        ) -> WebsiteProviderResult<WebsiteContentResolution> {
            Ok(WebsiteContentResolution::Found(ResolvedWebsiteContent {
                content_handle: WebsiteProviderContentHandle::new("activation-content").unwrap(),
                metadata: WebsiteContentMetadata {
                    content_type: "text/html".to_owned(),
                    content_length: 16,
                    etag: "\"activation\"".to_owned(),
                    last_modified: "2026-07-22T00:00:00Z".to_owned(),
                    content_version: "2".to_owned(),
                    provider_generation: "2".to_owned(),
                    range_supported: true,
                },
            }))
        }

        async fn open_static_content(
            &self,
            _request: &OpenWebsiteContentRequest,
        ) -> WebsiteProviderResult<OpenedWebsiteContent> {
            unreachable!("HEAD activation probes must not open response bodies")
        }
    }

    #[tokio::test]
    async fn watcher_retries_an_unchanged_candidate_after_transient_provider_failure() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("runtime-set.json");
        std::fs::write(&source, empty_runtime_set(1)).unwrap();
        let (initial, fingerprint) = load_runtime_set(&source).unwrap();
        let registry = Arc::new(WebsiteRuntimeRegistry::new(
            initial.runtime_set().node_uuid(),
            initial.runtime_set().environment(),
        ));
        registry
            .activate(Arc::clone(initial.runtime_set()))
            .unwrap();
        let provider = Arc::new(FlakyStaticProvider {
            validations: AtomicUsize::new(0),
        });
        let mut providers = WebsiteProviderRegistry::new();
        providers
            .register_static(WebsiteProviderType::Drive, provider.clone())
            .unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let watcher_registry = Arc::clone(&registry);
        let watcher_source = source.clone();
        let watcher = tokio::spawn(async move {
            watch_runtime_set(
                RuntimeSetWatchContext {
                    registry: watcher_registry,
                    path: watcher_source,
                    recovery_store: None,
                    providers: Arc::new(providers),
                    tenant_scope_hash: "1".repeat(64),
                    validation_concurrency: 1,
                    poll_interval: Duration::from_millis(10),
                },
                Some(fingerprint),
                stop_rx,
            )
            .await;
        });

        std::fs::write(&source, provider_runtime_set(2)).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if registry.current().unwrap().generation() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        stop_tx.send(true).unwrap();
        watcher.await.unwrap();
        assert_eq!(provider.validations.load(Ordering::SeqCst), 2);
    }

    fn empty_runtime_set(generation: u64) -> Vec<u8> {
        runtime_set(
            generation,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "default",
        )
    }

    fn provider_runtime_set(generation: u64) -> Vec<u8> {
        let mut value: Value = serde_json::from_slice(&runtime_set(
            generation,
            "node-0001",
            WebsiteRuntimeEnvironment::Production,
            "provider",
        ))
        .unwrap();
        let mut descriptor = json!({
            "schemaVersion": "sdkwork.website-runtime.v1",
            "kind": "sdkwork.website-runtime.descriptor",
            "revisionUuid": format!("revision-{generation:04}"),
            "appUuid": "site-provider-retry",
            "tenantScopeHash": "1".repeat(64),
            "environment": "production",
            "generatedAt": "2026-07-22T00:00:00Z",
            "compilerVersion": "sdkwork-deploy-runtime-compiler/1",
            "descriptorSha256": "0".repeat(64),
            "appDefaultVariantUuid": "variant-default",
            "bindings": [{
                "bindingUuid": "binding-primary",
                "hostname": "retry.example.com",
                "pathPrefix": "/",
                "action": { "type": "SERVE" }
            }],
            "variants": [{
                "variantUuid": "variant-default",
                "label": "Default"
            }],
            "variantRules": [],
            "resources": [{
                "resourceUuid": "resource-drive",
                "provider": {
                    "providerType": "DRIVE",
                    "providerResourceUuid": "website-root-0001",
                    "providerContractVersion": "drive.website-root.v1"
                },
                "capabilities": {
                    "staticContent": true,
                    "wikiRoutes": false,
                    "wikiSearch": false,
                    "rangeRequests": true
                }
            }],
            "mounts": [{
                "mountUuid": "mount-default",
                "variantUuid": "variant-default",
                "pathPrefix": "/",
                "resourceUuid": "resource-drive",
                "handler": "STATIC",
                "translation": { "mode": "ROOT", "resourceSubpath": "/" },
                "indexFiles": ["index.html"]
            }],
            "deliveryPolicy": {
                "providerTimeoutMs": 2500,
                "metadataCacheTtlSeconds": 60,
                "negativeCacheTtlSeconds": 5,
                "staleWhileRevalidateSeconds": 30,
                "maximumObjectBytes": 1024
            },
            "securityPolicy": {
                "forceHttps": true,
                "denyDotFiles": true,
                "deniedPathPrefixes": []
            },
            "limits": {
                "maximumBindings": 8,
                "maximumVariants": 8,
                "maximumVariantRules": 8,
                "maximumResources": 8,
                "maximumMounts": 8,
                "maximumIndexFilesPerMount": 8,
                "maximumPathBytes": 2048,
                "maximumPathSegments": 64
            },
            "observabilityPolicy": {
                "accessLogEnabled": true,
                "usageMeteringEnabled": true,
                "traceSampleRatePerMille": 10
            }
        });
        let descriptor_contract: WebsiteRuntimeDescriptor =
            serde_json::from_value(descriptor.clone()).unwrap();
        descriptor["descriptorSha256"] =
            Value::String(website_runtime_descriptor_sha256(&descriptor_contract).unwrap());
        value["descriptors"] = json!([descriptor]);
        value["snapshotSha256"] = Value::String("0".repeat(64));
        let snapshot: WebsiteRuntimeSetSnapshot = serde_json::from_value(value.clone()).unwrap();
        value["snapshotSha256"] =
            Value::String(website_runtime_set_snapshot_sha256(&snapshot).unwrap());
        serde_json::to_vec(&value).unwrap()
    }

    fn runtime_set(
        generation: u64,
        node_uuid: &str,
        environment: WebsiteRuntimeEnvironment,
        identity: &str,
    ) -> Vec<u8> {
        let environment = environment.as_str();
        let mut value = json!({
            "schemaVersion": "sdkwork.website-runtime-set.v1",
            "kind": "sdkwork.website-runtime-set.snapshot",
            "snapshotUuid": format!("snapshot-{generation:04}-{identity}"),
            "nodeUuid": node_uuid,
            "environment": environment,
            "generation": generation,
            "generatedAt": "2026-07-21T00:00:00Z",
            "compilerVersion": "deploy-runtime-set-compiler/1",
            "snapshotSha256": "0".repeat(64),
            "maximumSites": 8,
            "descriptors": []
        });
        let snapshot: WebsiteRuntimeSetSnapshot = serde_json::from_value(value.clone()).unwrap();
        value["snapshotSha256"] =
            Value::String(website_runtime_set_snapshot_sha256(&snapshot).unwrap());
        serde_json::to_vec(&value).unwrap()
    }
}

/// Build the app publishing domain fallback resolver when the host config
/// declares an enabled `appDomainFallback` section and the Deploy lookup is
/// available. The embedded lookup resolves through the shared Deploy
/// database (same process as the deploy control plane in standalone
/// deployments); without the management feature or the shared pool the
/// fallback stays disabled and unmatched hosts keep the regular 404.
#[cfg(feature = "management")]
fn build_deploy_fallback(
    app_config: &sdkwork_webserver_core::config::WebServerAppConfig,
    providers: std::sync::Arc<sdkwork_webserver_delivery_runtime::WebsiteProviderRegistry>,
    node_uuid: &str,
    environment: WebsiteRuntimeEnvironment,
) -> Option<std::sync::Arc<crate::deploy_fallback::DeployFallbackResolver>> {
    use sdkwork_database_sqlx::process_shared_database_pool;

    let config = app_config.app_domain_fallback.as_ref()?;
    if !config.enabled {
        return None;
    }
    let Some(pool) = process_shared_database_pool() else {
        tracing::warn!(
            "app-domain fallback is enabled but the shared database pool is unavailable; unmatched hosts keep 404"
        );
        return None;
    };
    // The gateway only ever installs the PostgreSQL pool; the enum is
    // single-variant in this build (bootstrap installs postgres pools only).
    let sdkwork_database_sqlx::DatabasePool::Postgres(pool, _) = pool;
    let lookup = std::sync::Arc::new(crate::deploy_fallback::EmbeddedDeployServerLookup::new(
        sdkwork_api_webserver_assembly::DeployRepository::new_lookup(pool),
    ));
    let resolver = crate::deploy_fallback::DeployFallbackResolver::new(
        std::sync::Arc::new(config.clone()),
        lookup,
        providers,
        node_uuid,
        environment,
    );
    // `deploy_app.nginx_conf` (and its `deploy_nginx_config` overrides) is
    // materialized onto the edge through the edge node runtime, the same plane
    // the node agent uses. When this node does not materialize nginx site files
    // the resolver keeps the configuration cached and observable only.
    let resolver = match crate::deploy_nginx_sink::EdgeNginxSiteSink::from_env() {
        Some(sink) => resolver.with_nginx_site_sink(sink),
        None => resolver,
    };
    Some(std::sync::Arc::new(resolver))
}

/// 装载域名归属校验文件的进程级共享读取源。
///
/// 与 [`build_deploy_fallback`] 同一数据通道（共享 Deploy 数据库的进程内
/// 查询），但不受 `appDomainFallback` 开关约束：验证文件是域名归属验证的
/// 一部分，不是应用回退的一部分。共享库不可用时保持未装载并留下一条
/// 说明，验证文件的请求随后落到宿主应用自己的 404 上。
#[cfg(feature = "management")]
fn install_verification_file_source() {
    use sdkwork_database_sqlx::process_shared_database_pool;

    let Some(pool) = process_shared_database_pool() else {
        tracing::warn!(
            "shared database pool is unavailable; domain verification files will not be served"
        );
        return;
    };
    let sdkwork_database_sqlx::DatabasePool::Postgres(pool, _) = pool;
    // 两个控制面各自的验证文件登记，边缘按主机名先 Deploy、再 Web Server
    // 合并查找；Web Server 侧的读取走该表所属的 repository 契约，边缘不另
    // 写一份 SQL。
    let merged = crate::data_plane::verification_file::MergedVerificationFileSource::new(
        std::sync::Arc::new(
            crate::data_plane::verification_file::DeployVerificationFileSource::new(
                sdkwork_api_webserver_assembly::DeployRepository::new_lookup(pool.clone()),
            ),
        ),
        std::sync::Arc::new(
            crate::data_plane::verification_file::WebserverVerificationFileSource::new(pool),
        ),
    );
    let source = crate::data_plane::verification_file::CachedVerificationFileSource::new(
        std::sync::Arc::new(merged),
    );
    crate::data_plane::verification_file::install_shared_source(source);
}

/// Non-management builds never construct the embedded Deploy lookup; the
/// fallback is disabled and unmatched hosts keep the regular 404.
#[cfg(not(feature = "management"))]
fn build_deploy_fallback(
    _app_config: &sdkwork_webserver_core::config::WebServerAppConfig,
    _providers: std::sync::Arc<sdkwork_webserver_delivery_runtime::WebsiteProviderRegistry>,
    _node_uuid: &str,
    _environment: WebsiteRuntimeEnvironment,
) -> Option<std::sync::Arc<crate::deploy_fallback::DeployFallbackResolver>> {
    None
}
