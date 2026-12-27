#!/usr/bin/env node
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const baseline = readFileSync(
  path.join(ROOT, 'database/ddl/baseline/postgres/0001_webserver_baseline.sql'),
  'utf8',
);
const up = readFileSync(
  path.join(
    ROOT,
    'database/migrations/postgres/0032_webserver_reference_index_hardening.up.sql',
  ),
  'utf8',
);

const indexes = [
  'idx_webserver_domain_verification_tenant_domain',
  'idx_webserver_tls_policy_tenant_binding',
  'idx_webserver_certificate_identifier_tenant_cert',
  'idx_webserver_certificate_version_tenant_cert',
  'idx_webserver_listener_cert_binding_tenant_binding',
  'idx_webserver_listener_cert_binding_desired_version',
  'idx_webserver_listener_cert_binding_current_version',
  'idx_webserver_cert_node_state_tenant_cert',
  'idx_webserver_cert_node_state_cert_version',
  'idx_webserver_runtime_observation_assignment',
  'idx_webserver_application_tenant_site',
  'idx_webserver_cluster_event_host',
  'idx_webserver_cluster_heartbeat_host',
  'idx_webserver_cluster_peer_message_from_instance',
];

for (const index of indexes) {
  assert.match(baseline, new RegExp(`CREATE INDEX IF NOT EXISTS ${index}`));
  assert.match(up, new RegExp(`CREATE INDEX CONCURRENTLY IF NOT EXISTS ${index}`));
}
assert.match(
  baseline,
  /idx_webserver_domain_verification_tenant_domain\s+ON webserver_domain_verification \(tenant_id, domain_id\)/,
);
assert.match(
  up,
  /idx_webserver_cluster_peer_message_from_instance\s+ON webserver_cluster_peer_message \(tenant_id, from_instance_id\)/,
);

process.stdout.write('webserver-reference-indexes.contract.test.mjs passed\n');
