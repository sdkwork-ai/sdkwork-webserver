-- sdkwork:migration
-- id: 0032_webserver_reference_index_hardening
-- engine: postgres
-- module: sdkwork-webserver
-- purpose: Revert the composite reference/supporting indexes.
-- reversible: true
-- rollback: down-migration
-- transactional: false
-- lock: share-update-exclusive (DROP INDEX CONCURRENTLY does not block reads/writes)
-- lock_timeout: 5s
-- statement_timeout: 30min

SET lock_timeout = '5s';
SET statement_timeout = '30min';

DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_domain_verification_tenant_domain;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_tls_policy_tenant_binding;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_certificate_identifier_tenant_cert;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_certificate_version_tenant_cert;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_listener_cert_binding_tenant_binding;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_listener_cert_binding_desired_version;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_listener_cert_binding_current_version;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_cert_node_state_tenant_cert;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_cert_node_state_cert_version;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_runtime_observation_assignment;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_application_tenant_site;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_cluster_event_host;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_cluster_heartbeat_host;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_cluster_peer_message_from_instance;
