//! Framework-independent Web Server configuration and runtime helpers.

// `ModuleImportError` deliberately carries rich diagnostics (path, reason,
// source); boxing every variant would obscure the API for a size lint.
#![allow(clippy::result_large_err)]
mod canonical_json;
mod fs_bounds;
mod json_schema;

pub mod config;
pub mod config_paths;
pub mod drive_certificates;
pub mod module_imports;
pub mod nginx;
pub mod nginx_activation;
pub mod runtime_config;
pub mod runtime_env;
pub mod tls_runtime;
pub mod website_runtime;

pub use config::{
    apply_rewrites, apply_rewrites_with, apply_sub_filters, apr1_hash, browser_variable_values,
    classify_browser, evaluate_access, evaluate_access_first_match_allow, evaluate_auth_basic,
    evaluate_geo, evaluate_map, evaluate_split_clients, evaluate_stream_sets, evaluate_userid,
    expand_map_template, expand_proxy_pass_template, expand_stream_template, expand_template,
    format_cookie_time, gzip_disabled_for_user_agent, hostname_upstream_allowed_cidrs,
    inspect_webserver_config_revision, invalid_referer, is_capture_variable,
    load_and_compile_webserver_config, load_and_compile_webserver_config_json,
    load_and_compile_webserver_config_revision, md5_hex, murmur_hash2, normalize_authority_host,
    normalize_server_name, normalize_tls_server_name, normalize_uri_path,
    normalize_uri_path_with_options, parse_geoip_proxy, parse_htpasswd, parse_limit_conn,
    parse_limit_conn_zone, parse_limit_req, parse_limit_req_zone, parse_rewrite, resolve_map_value,
    resolve_nginx_sidecar_path, resolve_stream_pass_target, resolve_webserver_config_path,
    server_name_covers, sub_filter_content_type_matches, template_variables, unix_path_is_confined,
    unix_target_path, upstream_ip_is_allowed, validate_geoip_config, validate_map_definitions,
    validate_md5_template, validate_param_name, validate_param_value, validate_proxy_pass_template,
    verify_md5_link, verify_secret_link, verify_secure_link, wildcard_server_name_covers,
    AccessAction, AccessDecision, AccessRuleConfig, AcmeHttp01Config, AdditionConfig,
    AppDomainFallbackConfig, AppDomainFallbackLookup, AuthBasicConfig, AuthBasicDecision,
    AuthBasicUserConfig, AuthRequestConfig, AuthRequestSetConfig, AutoindexConfig, AutoindexFormat,
    BrowserClass, BrowserConfig, CachePolicyConfig, CertificateConfig, CertificateSource,
    CgiCacheConfig, CgiCacheValidRule, CgiUpstreamProtocol, CharsetConfig, ClientAuthConfig,
    ClientAuthMode, CompiledWebServerApp, CompiledWebServerRevision, ConfigDiagnostic,
    ConfigFormat, ConfigLoadOptions, ConfigProviderType, ConfigSource, CookieRewritePolicyConfig,
    CustomHeaderConfig, ErrorPageConfig, ExpiresMode, GeoIpConfig, GeoIpDatabaseError,
    GeoIpDatabaseKind, GeoIpDatabaseMetadata, GeoIpDatabases, GeoIpRequestState, GzipConfig,
    GzipProxiedConfig, GzipStaticMode, HtpasswdParseError, IfConditionConfig, IfModifiedSinceMode,
    IfOperatorConfig, JsonConfigSource, LimitConnConfig, LimitConnParseError, LimitConnZoneConfig,
    LimitReqConfig, LimitReqParseError, LimitReqZoneConfig, ListenerConfig, ListenerProtocol,
    ListenerTlsRuntime, LoadedWebServerConfig, MailAuthHttpConfig, MailAuthMechanism,
    MailClientVerifyMode, MailConfig, MailProxyConfig, MailProxyTlsConfig, MailServerConfig,
    MailServerProtocol, MailStarttlsMode, MailTlsConfig, MailTlsProtocol, MapConfig,
    MapEntryConfig, MapVariables, MimeTypeConfig, MirrorConfig, ModernBrowserName,
    ModernBrowserRule, NginxConfConfigSource, NginxConfig, ProviderCachePolicy, ProxyCacheConfig,
    ProxyProtocolConfig, ProxyProtocolCrc32cPolicy, ProxyProtocolVersion,
    ProxyRedirectPolicyConfig, ProxyResponsePolicyConfig, ProxyRewriteRegexRuleConfig,
    ProxyRewriteRuleConfig, ProxyTimeoutsConfig, RedirectPolicyConfig, ReloadConfig, ReloadMode,
    ResolverConfig, ResourceConfig, ResourcePressureConfig, ResourceSampleFailurePolicy,
    RewriteApplyError, RewriteFlag, RewriteOutcome, RewriteParseError, RewritePhaseOpConfig,
    RewriteRuleConfig, RouteConfig, RouteMatchConfig, RoutePathType, SecureLinkFailure,
    SecureLinkMode, SecurityHeadersConfig, SelectedRoute, SatisfyMode, StreamProtocol, StreamServerConfig,
    StreamTargetConfig, StreamTlsMode, StreamVariableFacts, StrictTransportSecurityConfig,
    SubFilterConfig, SubFilterRule, TlsCertificateResolution, TlsPolicyConfig, TlsVersion,
    TomlConfigSource, TrustedProxyConfig, TrustedProxyHeader, UpstreamActiveHealthConfig,
    UpstreamActiveHealthMethod, UpstreamAddressPolicyConfig, UpstreamBufferingConfig,
    UpstreamConfig, UpstreamHashConfig, UpstreamHashKeyVar, UpstreamLoadBalancingStrategy,
    UpstreamParamConfig, UpstreamPassiveHealthConfig, UpstreamRetryCondition, UpstreamRetryConfig,
    UpstreamStoreConfig, UpstreamTempPolicyConfig, UpstreamTlsConfig, UpstreamTlsTrustMode,
    UriPathNormalizationError, UsageMeteringChannel, UsageMeteringConfig, UserIdConfig,
    UserIdExpires, UserIdFlags, UserIdMode, UserIdRequestState, UserIdSameSite, VirtualHostConfig,
    WebServerAppConfig, WebServerConfigError, WebServerConfigFileRevision, WebServerConfigLoader,
    WebServerLimits, XFrameOptions, ACME_HTTP_01_CHALLENGE_PREFIX, APP_ROOT_ENV,
    DEFAULT_HTTP2_CHUNK_SIZE, DEFAULT_MAX_RANGES, DEPLOYMENT_PROFILE_ENV, ENVIRONMENT_ENV,
    HTTP2_MAX_FRAME_SIZE, MAX_CONFIG_BYTES, MAX_REWRITE_INTERNAL_REDIRECTS, MAX_REWRITE_PHASE_OPS,
    MAX_REWRITE_PHASE_VARIABLES, MAX_SUB_FILTER_BODY_BYTES, NGINX_CONFIG_FILE_ENV,
    WEBSERVER_CONFIG_FILE_ENV, WEBSERVER_CONFIG_FILE_NAME,
};
pub use config_paths::{
    canonical_acme_live_root, canonical_certificate_domain_directory, canonical_certificate_file,
    canonical_certificate_key_file, canonical_certificates_directory,
    canonical_data_plane_config_path, canonical_runtime_config_path, canonical_secrets_directory,
    canonical_webserver_config_directory, runtime_config_override_from_env,
    ACME_CERT_LIVE_ROOT_ENV, ACME_LIVE_SUBDIR, APPLICATION_CODE, CERTIFICATES_SUBDIR,
    CERTIFICATE_CHAIN_FILE_NAME, CERTIFICATE_FILE_NAME, CERTS_URI_SCHEME,
    DATA_PLANE_CONFIG_FILE_ENV, DATA_PLANE_CONFIG_FILE_NAME, LINUX_CONFIG_ROOT,
    PRIVATE_KEY_FILE_NAME, RUNTIME_CONFIG_FILE_ENV, RUNTIME_CONFIG_FILE_ENV_LEGACY,
    RUNTIME_CONFIG_FILE_NAME, SECRETS_SUBDIR,
};
pub use module_imports::{
    is_nginx_conf_path, load_module_import_app_config, merge_import_specs,
    module_dir_id_from_nginx_sidecar, parse_env_imports, resolve_import_environment,
    resolve_import_path, resolve_import_profile, sidecar_profile_environment, validate_imports,
    validate_module_import, ModuleImportError, ModuleImportValidation, WebserverImportEntry,
    WebserverModuleImport, MODULE_IMPORTS_ENV,
};
pub use nginx::prefer_h5_surface;
pub use nginx_activation::scan_nginx_directive_risks;
pub use runtime_config::{
    compile_merged_imports_app, configured_module_imports, expand_webserver_import_includes,
    imported_certificate_names, load_runtime_toml_config, merged_imports_app_config,
    parse_runtime_toml_config, resolve_runtime_config_path, validate_configured_module_imports,
    RuntimeTomlConfig, IMPORT_LISTENER_PORTS_ENV,
};
pub use runtime_env::{
    web_dev_auth_bypass_enabled, web_environment_name, web_is_platform_operator_tenant,
    web_is_production_like_environment, web_platform_operator_tenant_id,
    web_use_dev_inline_auth_resolver, DEFAULT_PLATFORM_OPERATOR_TENANT_ID,
    PLATFORM_OPERATOR_TENANT_ID_ENV,
};
