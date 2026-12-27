-- sdkwork:migration
-- id: 0033_webserver_tenant_scope_indexes
-- engine: postgres
-- module: sdkwork-webserver
-- purpose: Revert the tenant-leading env/health-check indexes.
-- reversible: true
-- rollback: down-migration
-- transactional: false
-- lock: share-update-exclusive (DROP INDEX CONCURRENTLY does not block reads/writes)
-- lock_timeout: 5s
-- statement_timeout: 30min

SET lock_timeout = '5s';
SET statement_timeout = '30min';

DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_env_variable_tenant_site_env_status;
DROP INDEX CONCURRENTLY IF EXISTS idx_webserver_health_check_tenant_site_status;
