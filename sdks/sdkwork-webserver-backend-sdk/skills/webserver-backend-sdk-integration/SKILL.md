---
name: webserver-backend-sdk-integration
description: Use when integrating, calling, or reviewing the sdkwork-webserver-backend-sdk SDK for the backend-api surface so that an agent installs the right language package, wires authentication, and calls generated resource operations correctly.
license: AGPL-3.0-or-later
allowed-tools: Read, Grep, Glob, Bash
owner: sdkwork-webserver
module: sdkwork-webserver-backend-sdk
standards: SDK_DOCUMENTATION_SPEC.md, SDK_SPEC.md, AGENT_SKILLS_SPEC.md
---

# sdkwork-webserver-backend-sdk Integration

## When to use

Use this skill when a task installs, configures, calls, reviews, or troubleshoots the `sdkwork-webserver-backend-sdk` SDK (`sdkwork-webserver-backend-api`, `/backend/v3/api`) from application, service, or tooling code.

Do not use this skill for dependency-owned capabilities, for regenerating OpenAPI contracts, or for replacing missing methods with raw HTTP.

## Inputs

- `sdks/sdkwork-webserver-backend-sdk/sdk-capabilities.json` — machine-readable operations, languages, dependencies, constraints
- `sdks/sdkwork-webserver-backend-sdk/AGENTS.md` — integration rules and call pattern
- `sdks/sdkwork-webserver-backend-sdk/README.md` — contract table and generated operation index
- Target repository bootstrap and credential wiring code

## Workflow

1. Read `sdks/sdkwork-webserver-backend-sdk/sdk-capabilities.json` to confirm the authority, surface, auth modes, and target language package.
2. Pick the consumer package for the target language from the list below. Never import the `-generated-` transport package from application code.
   - TypeScript: `@sdkwork/webserver-backend-sdk` — `npm install @sdkwork/webserver-backend-sdk` (materialized)
   - Python: `sdkwork-webserver-backend-sdk` — `pip install sdkwork-webserver-backend-sdk` (materialized)
   - Go: `github.com/sdkwork/sdkwork-webserver-backend-sdk` — `go get github.com/sdkwork/sdkwork-webserver-backend-sdk` (materialized)
   - Java: `com.sdkwork:sdkwork-webserver-backend-sdk` — `mvn dependency:get -Dartifact=com.sdkwork:sdkwork-webserver-backend-sdk:LATEST` (materialized)
   - Kotlin: `com.sdkwork:sdkwork-webserver-backend-sdk` — `implementation("com.sdkwork:sdkwork-webserver-backend-sdk:LATEST")` (materialized)
   - Rust: `sdkwork-webserver-backend-sdk` — `cargo add sdkwork-webserver-backend-sdk` (materialized)
   - C#: `SDKWork.WebserverBackendSdk` — `dotnet add package SDKWork.WebserverBackendSdk` (materialized)
   - Swift: `sdkwork-webserver-backend-sdk` — `# Add package dependency: sdkwork-webserver-backend-sdk` (materialized)
3. Confirm the caller lives in a `backend-admin` package or trusted backend service before constructing this backend SDK client.
4. Call resource-style operation ids from the capability index (for example `client.<resource>.<action>(...)`); use `.raw` only when status, headers, or the full envelope are needed.
5. Map failures through `ProblemDetail` (`code`, `traceId`); never parse legacy string result codes or synthesize `traceId`/`X-Request-Id`.
6. If a capability is missing, extend the owning OpenAPI contract and regenerate; never patch `generated/`.

## Rules

- Follow `SDK_DOCUMENTATION_SPEC.md`, `SDK_SPEC.md`, and `AGENT_SKILLS_SPEC.md`.
- Do not edit generated transport output under `generated/` by hand.
- Do not send tenant selectors, manual auth headers, `X-Request-Id`, or client-generated trace ids.
- Do not copy dependency-owned operations into this SDK; use packages from `sdkDependencies`.
- This is a backend-admin SDK: never expose it from app or user-facing packages.
- Do not hard-code credentials, tokens, or environment-specific base URLs.

## Verification

Run from the repository root:

```bash
node ../sdkwork-specs/tools/check-sdk-docs-standard.mjs --repo .
```

## Output

Report the chosen language package, the wired credential mechanism, the resource operations used, and the verification result for `sdkwork-webserver-backend-sdk`. Leave generated code untouched and no new artifacts beyond the requested integration change.
