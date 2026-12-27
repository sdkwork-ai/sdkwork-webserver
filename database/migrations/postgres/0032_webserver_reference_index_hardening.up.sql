-- sdkwork:migration
-- id: 0032_webserver_reference_index_hardening
-- engine: postgres
-- module: sdkwork-webserver
-- purpose: Add leading supporting indexes for composite foreign-key/reference
--   columns (tenant-scoped domain/certificate/site/host relations) so parent
--   updates/deletes and tenant-scoped joins do not scan child tables.
-- reversible: true
-- rollback: down-migration
-- transactional: false
-- lock: share-update-exclusive (concurrent builds; does not block reads/writes)
-- lock_timeout: 5s
-- statement_timeout: 30min
--
-- Run each statement outside a transaction (CREATE INDEX CONCURRENTLY is
-- rejected inside one). An interrupted build may leave an invalid index; drop
-- that exact invalid index and rerun.

SET lock_timeout = '5s';
SET statement_timeout = '30min';

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_domain_verification_tenant_domain
    ON webserver_domain_verification (tenant_id, domain_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_tls_policy_tenant_binding
    ON webserver_tls_policy (tenant_id, site_binding_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_certificate_identifier_tenant_cert
    ON webserver_certificate_identifier (tenant_id, certificate_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_certificate_version_tenant_cert
    ON webserver_certificate_version (tenant_id, certificate_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_listener_cert_binding_tenant_binding
    ON webserver_listener_certificate_binding (tenant_id, site_binding_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_listener_cert_binding_desired_version
    ON webserver_listener_certificate_binding (certificate_id, desired_version_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_listener_cert_binding_current_version
    ON webserver_listener_certificate_binding (certificate_id, current_version_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_cert_node_state_tenant_cert
    ON webserver_certificate_node_state (tenant_id, certificate_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_cert_node_state_cert_version
    ON webserver_certificate_node_state (certificate_id, certificate_version_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_runtime_observation_assignment
    ON webserver_runtime_observation (tenant_id, assignment_id, server_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_application_tenant_site
    ON webserver_application (tenant_id, site_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_cluster_event_host
    ON webserver_cluster_event (tenant_id, host_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_cluster_heartbeat_host
    ON webserver_cluster_heartbeat (tenant_id, host_id);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_cluster_peer_message_from_instance
    ON webserver_cluster_peer_message (tenant_id, from_instance_id);
