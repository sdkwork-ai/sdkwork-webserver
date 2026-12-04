# Repository Guidelines
<!-- SDKWORK-AGENTS-GENERATED: v2 -->
## SDKWORK Soul
Read `../../../sdkwork-specs/SOUL.md` before executing tasks in this application root. Follow specs before memory, dictionary before context, stop on ambiguity, and evidence before completion.
## SDKWORK Standards
Resolve this standards root once for the current task:
- `../../../sdkwork-specs/README.md`
- `../../../sdkwork-specs/SOUL.md`
- `../../../sdkwork-specs/AGENTS_SPEC.md`
Read only the relevant README task-matrix row or navigation heading, then load the selected authority sections. Do not copy global standard bodies into this application. If these relative paths do not resolve, stop and report the broken workspace layout.
## Application Identity
Read `agent.app.config.json` for H5 application identity, SDK inventory, release metadata, packaging, and app-owned capabilities. Read `../../agent.app.config.json` for repository-wide Web Server identity. This is the H5 Adaptive Web surface for Web Server: public-origin selection follows `../../../sdkwork-specs/APP_CLIENT_ARCHITECTURE_ALIGNMENT_SPEC.md` §2.1 (mobile → H5, fallback PC). Concrete browser runtime values come from this application's `etc/` profiles and materialized runtime-env output; neither app manifest is runtime configuration authority.
## Local Dictionary Structure
- `AGENTS.md`: application agent entrypoint and relative SDKWork spec index.
- `agent.app.config.json`: H5 application identity and capability metadata.
- `specs/`: application composition contract.
- `src/`: thin H5 shell and adaptive web surface composition.
- `etc/`: deployable-root source configuration for browser profiles.
- `public/`: materialized public runtime configuration and static browser assets.
- `scripts/`: deterministic application build and configuration tools.
- `tests/`: application architecture and interaction contract tests.
- `package.json`, `vite.config.ts`, `tsconfig.json`: build and language manifests.
## Spec Resolution Order
Use dynamic progressive loading:
1. Read this file and `../../AGENTS.md`.
2. Read application identity and the nearest `specs/component.spec.json` only when the task touches those contracts.
3. Locate the relevant row in `../../../sdkwork-specs/README.md`.
4. Read only the task-selected global specs.
5. Inspect implementation files after the dictionary and relevant specs are clear.
Language-specific standards are loaded on demand only; do not load unrelated language, runtime, UI, deployment, or SDK specs as a startup bundle.
## Required Specs By Task Type
- Any code change: `../../../sdkwork-specs/CODE_STYLE_SPEC.md`, `../../../sdkwork-specs/NAMING_SPEC.md`, and only the touched language/framework spec.
- TypeScript/Node: `../../../sdkwork-specs/TYPESCRIPT_CODE_SPEC.md`.
- Frontend: `../../../sdkwork-specs/FRONTEND_CODE_SPEC.md`, `../../../sdkwork-specs/FRONTEND_SPEC.md`, `../../../sdkwork-specs/APP_H5_ARCHITECTURE_SPEC.md`, and `../../../sdkwork-specs/APP_CLIENT_ARCHITECTURE_ALIGNMENT_SPEC.md`.
- SDK integration: `../../../sdkwork-specs/APP_SDK_INTEGRATION_SPEC.md`, `../../../sdkwork-specs/SDK_SPEC.md`, and `../../../sdkwork-specs/APP_PERMISSION_COMPOSITION_SPEC.md`.
- Package command changes: `../../../sdkwork-specs/PNPM_SCRIPT_SPEC.md`.
- Packaging workflow changes: `../../../sdkwork-specs/GITHUB_WORKFLOW_SPEC.md`.
- Security/auth changes: `../../../sdkwork-specs/IAM_SPEC.md` and `../../../sdkwork-specs/SECURITY_SPEC.md`.
## Code Style Rules
Build scripts, dev runners, and `pnpm clean` must follow `../../../sdkwork-specs/CODE_STYLE_SPEC.md` §7. Consume Web remote capabilities through the generated SDK facades declared by component specs; generated SDK output must not be hand-edited. Feature code must not create raw HTTP transports, manual auth headers, or local SDK forks.
## Build, Test, and Verification
Choose the narrowest check for the changed surface, then broaden only when the change crosses an application boundary:
```text
pnpm typecheck
pnpm test
pnpm build
pnpm check
```
Mutating `bootstrap-*`, `align-*`, `sync-*`, and `--write` commands are not verification defaults. Use them only for an explicitly scoped repair or migration and inspect the resulting diff.
## Agent Execution Rules
This application is a Vite browser renderer for the H5 adaptive surface. Runtime values are sourced from `etc/` and materialized public configuration. Do not introduce a browser-side provider secret, Node proxy, fake-success fallback, or dependency SDK transport deep import.
## Task-Specific Standards
List/search work loads `../../../sdkwork-specs/PAGINATION_SPEC.md` and runs `check-pagination.mjs`. Source configuration work loads `../../../sdkwork-specs/SOURCE_CONFIG_SPEC.md` and runs `check-source-config-standard.mjs`; `etc/` is this deployable root's source configuration boundary.

HTTP API contract work follows the global authority directly: `../sdkwork-specs/API_SPEC.md` section 4.5 and sections 14-16 (envelope, ProblemDetail, int64 wire, operation patterns), refreshed and verified with `check-api-operation-patterns.mjs` / `check-api-response-envelope.mjs` — the normative body is not copied here.
## Human Review Rules
Human review is required for breaking public API changes, security exceptions, generated SDK ownership changes, destructive operations, permission catalog changes, and public-origin selection changes.

<!-- SDKWORK-TENANT-IDENTITY-STANDARD: v1 -->
## Tenant Identity Is Server-Resolved (API_SPEC §10, FRONTEND_SPEC §6)

The caller's tenant and organization are resolved by the server from the verified credential.
A client does not choose them.

- A client MUST NOT supply `tenantId`, `organizationId`, `tenant_id`, `organization_id`,
  `X-Tenant-Id`, or an equivalent value to identify **the caller's own** tenant or organization.
  Ordinary business traffic is authenticated by `Authorization` and `Access-Token` alone; the
  server resolves ambient scope from those credentials. Passing the caller's own tenant id is a
  defect even when the server would verify it, because it creates a second tenant authority that
  disagrees across surfaces — a desktop WebView and a browser tab hold separate token stores — and
  then fails closed for reasons unrelated to the request.
- A client MUST NOT decode a JWT to obtain `tenant_id`, `organization_id`, `user_id`, or any
  authorization-bearing claim and send it as request context. A tenant value the server
  *projected* into a session response MAY be read for display, but it is not a credential.
- The only permitted client-supplied tenant and organization ids are **target** ids of an
  administration operation: tenant or organization CRUD, cross-tenant membership, installation or
  application provisioning, or an organization-scoped business resource the caller is explicitly
  authorized to act in. Those operations are `backend-admin` or platform scoped, declare a
  platform/cross-tenant permission, and are verified server-side; a caller lacking the permission
  is rejected with `40301`/`40303`, never silently defaulted to a scope.
- When a client cannot resolve a tenant projection, it MUST still send the request with its
  credential and let the server resolve scope or reject it. A client-side throw before dispatch is
  a defect: it makes routing, account-group selection, and mock accounts unreachable and surfaces
  as "the request was never sent".

Authority: `../../../sdkwork-specs/API_SPEC.md` section 10, `../../../sdkwork-specs/FRONTEND_SPEC.md` section 6.

Verification (from the repository root):

```bash
node ../../../sdkwork-specs/tools/check-api-operation-patterns.mjs --workspace .
node ../../../sdkwork-specs/tools/sync-agent-tenant-identity-standard.mjs --root . --check
```

The first fails when a protected contract declares a current-tenant selector; the second fails
when this block is out of date.
<!-- /SDKWORK-TENANT-IDENTITY-STANDARD: v1 -->
