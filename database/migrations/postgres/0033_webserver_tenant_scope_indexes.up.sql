-- sdkwork:migration
-- id: 0033_webserver_tenant_scope_indexes
-- engine: postgres
-- module: sdkwork-webserver
-- purpose: Add tenant-leading list indexes for webserver_env_variable and
--   webserver_health_check counters/list reads that filter tenant_id + site_id.
-- reversible: true
-- rollback: down-migration
-- transactional: false
-- lock: share-update-exclusive (concurrent builds; does not block reads/writes)
-- lock_timeout: 5s
-- statement_timeout: 30min

SET lock_timeout = '5s';
SET statement_timeout = '30min';

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_env_variable_tenant_site_env_status
    ON webserver_env_variable (tenant_id, site_id, environment, status);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_webserver_health_check_tenant_site_status
    ON webserver_health_check (tenant_id, site_id, status);
