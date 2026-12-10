//! Systematic nginx configuration surface tests (capability matrix).
//!
//! Every supported nginx directive is exercised through
//! parse → materialize → validate with an assertion on the materialized
//! runtime model; every fail-closed form is asserted to produce a precise
//! diagnostic; stock `nginx.conf` tuning directives are asserted to load;
//! and `include` / `load_nginx_compat` / `merge_nginx_apps` round trips
//! are covered end to end.
//!
//! The matrix mirrors the http-core-v1 profile of
//! `specs/nginx-gap.catalog.json` and the directive surface documented in
//! `crates/sdkwork-webserver-core/src/nginx/mapping.rs`.

use std::path::Path;

use sdkwork_webserver_core::config::{
    ConfigFormat, ConfigLoadOptions, ListenerProtocol, MailAuthMechanism, MailClientVerifyMode,
    MailServerProtocol, MailStarttlsMode, ResourceConfig, RoutePathType, StreamTlsMode,
    UpstreamLoadBalancingStrategy, WebServerAppConfig, WebServerConfigLoader,
};
use sdkwork_webserver_core::nginx::{
    expand_includes, load_nginx_compat, materialize_nginx_app_default, merge_nginx_apps,
    parse_nginx_config, NginxConfigError,
};
use tempfile::TempDir;

/// nginx treats `\` as an escape introducer, so a native Windows path in a
/// directive does not name the file the test created. Tests spell paths the way
/// a portable nginx configuration must: with forward slashes.
fn nginx_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Parse + materialize + validate one configuration text.
fn materialize(text: &str) -> Result<WebServerAppConfig, NginxConfigError> {
    let parsed = parse_nginx_config(text, Path::new("site.conf")).expect("parse");
    materialize_nginx_app_default(&parsed, Path::new("/etc/nginx/sites-enabled"), "surface")
}

fn materialize_ok(text: &str) -> WebServerAppConfig {
    materialize(text).expect("materialize + validate")
}

/// Parse + materialize, expecting a fail-closed diagnostic containing
/// `expected`.
fn materialize_err(text: &str, expected: &str) {
    let error = materialize(text).expect_err("must fail closed");
    let message = error.to_string();
    assert!(
        message.contains(expected),
        "expected diagnostic containing `{expected}`, got: {message}"
    );
}

struct SurfaceCase {
    name: &'static str,
    nginx: &'static str,
    check: fn(&WebServerAppConfig),
}

/// Every supported directive family, materialized and asserted on the
/// runtime model.
const SURFACE: &[SurfaceCase] = &[
    SurfaceCase {
        name: "upstream weighted round-robin with keepalive",
        nginx: r#"
upstream api {
    server 127.0.0.1:9001 weight=2 max_fails=3 fail_timeout=10s;
    server 127.0.0.1:9002 backup;
    keepalive 32;
    keepalive_timeout 60s;
    keepalive_requests 1000;
}
server {
    listen 80;
    server_name api.example.com;
    location / { proxy_pass http://api; }
}
"#,
        check: |config| {
            let upstream = &config.upstreams[0];
            assert_eq!(upstream.id, "api");
            assert_eq!(
                upstream.load_balancing,
                UpstreamLoadBalancingStrategy::RoundRobin
            );
            assert_eq!(upstream.targets.len(), 2);
            assert_eq!(upstream.targets[0].weight, 2);
            assert!(upstream.targets[1].backup);
        },
    },
    SurfaceCase {
        name: "hostname upstream authorizes private Docker CIDRs",
        nginx: r#"
upstream gateway {
    least_conn;
    server gateway:3900;
    keepalive 32;
}
server {
    listen 80;
    server_name api-dev.example.com;
    location / { proxy_pass http://gateway; }
}
"#,
        check: |config| {
            let upstream = &config.upstreams[0];
            assert_eq!(upstream.id, "gateway");
            assert_eq!(upstream.targets[0].url, "http://gateway:3900");
            let cidrs = &upstream.address_policy.allowed_cidrs;
            assert!(
                cidrs.iter().any(|c| c.to_string() == "172.16.0.0/12"),
                "hostname upstream must authorize Docker bridge ranges: {cidrs:?}"
            );
            assert!(
                cidrs.iter().any(|c| c.to_string() == "192.168.0.0/16"),
                "hostname upstream must authorize 192.168.0.0/16: {cidrs:?}"
            );
        },
    },
    SurfaceCase {
        name: "upstream least_conn and random two least_conn",
        nginx: r#"
upstream lc { least_conn; server 127.0.0.1:9001; }
upstream rnd { random two least_conn; server 127.0.0.1:9002; }
server {
    listen 80;
    server_name lb.example.com;
    location /a/ { proxy_pass http://lc; }
    location /b/ { proxy_pass http://rnd; }
}
"#,
        check: |config| {
            let lc = config.upstreams.iter().find(|u| u.id == "lc").unwrap();
            assert_eq!(
                lc.load_balancing,
                UpstreamLoadBalancingStrategy::LeastConnections
            );
            let rnd = config.upstreams.iter().find(|u| u.id == "rnd").unwrap();
            assert_eq!(
                rnd.load_balancing,
                UpstreamLoadBalancingStrategy::RandomTwoLeastConnections
            );
        },
    },
    SurfaceCase {
        name: "upstream ip_hash and hash consistent",
        nginx: r#"
upstream sticky { ip_hash; server 127.0.0.1:8001; }
upstream by_uri { hash $request_uri consistent; server 127.0.0.1:8002; }
server {
    listen 80;
    server_name hash.example.com;
    location /a/ { proxy_pass http://sticky; }
    location /b/ { proxy_pass http://by_uri; }
}
"#,
        check: |config| {
            let sticky = config.upstreams.iter().find(|u| u.id == "sticky").unwrap();
            assert_eq!(sticky.load_balancing, UpstreamLoadBalancingStrategy::IpHash);
            let by_uri = config.upstreams.iter().find(|u| u.id == "by_uri").unwrap();
            assert_eq!(by_uri.load_balancing, UpstreamLoadBalancingStrategy::Hash);
            assert!(by_uri.hash.as_ref().unwrap().consistent);
        },
    },
    SurfaceCase {
        name: "upstream down and max_conns and slow_start",
        nginx: r#"
upstream api {
    server 127.0.0.1:9001 max_conns=64 slow_start=30s;
    server 127.0.0.1:9002 down;
}
server {
    listen 80;
    server_name api.example.com;
    location / { proxy_pass http://api; }
}
"#,
        check: |config| {
            let upstream = &config.upstreams[0];
            assert_eq!(upstream.targets.len(), 1, "down target is filtered out");
            assert_eq!(upstream.targets[0].max_connections, Some(64));
            assert_eq!(upstream.targets[0].slow_start_ms, Some(30_000));
        },
    },
    SurfaceCase {
        name: "listen forms: port, addr:port, [v6]:port, bare address",
        nginx: r#"
server {
    listen 80;
    listen 127.0.0.1:8080;
    listen [::]:80;
    listen [::1]:8081;
    listen 10.0.0.1;
    server_name forms.example.com;
    location / { return 200 "ok"; }
}
"#,
        check: |config| {
            let ports = config
                .listeners
                .iter()
                .map(|l| (l.bind.as_str(), l.port))
                .collect::<Vec<_>>();
            assert!(ports.contains(&("0.0.0.0", 80)));
            assert!(ports.contains(&("127.0.0.1", 8080)));
            assert!(ports.contains(&("::", 80)));
            assert!(ports.contains(&("::1", 8081)));
            assert!(
                ports.contains(&("10.0.0.1", 80)),
                "bare address defaults to port 80: {ports:?}"
            );
        },
    },
    SurfaceCase {
        name: "default server: first server then explicit default_server",
        nginx: r#"
server {
    listen 8080;
    server_name first.example.com;
    location / { return 200 "first"; }
}
server {
    listen 8080 default_server;
    server_name second.example.com;
    location / { return 200 "second"; }
}
"#,
        check: |config| {
            let listener = config.listeners.iter().find(|l| l.port == 8080).unwrap();
            assert_eq!(
                listener.default_virtual_host_ref.as_deref(),
                Some("second-example-com-8080")
            );
        },
    },
    SurfaceCase {
        name: "wildcard server_name materializes and validates",
        nginx: r#"
server {
    listen 80;
    server_name example.com *.example.com;
    location / { return 200 "ok"; }
}
"#,
        check: |config| {
            assert_eq!(
                config.virtual_hosts[0].server_names,
                vec!["example.com", "*.example.com"]
            );
        },
    },
    SurfaceCase {
        name: "ssl listener with SNI-shared 443 across servers",
        nginx: r#"
server {
    listen 443 ssl;
    server_name api.example.com;
    ssl_certificate /etc/ssl/api.pem;
    ssl_certificate_key /etc/ssl/api.key;
    location / { return 200 "api"; }
}
server {
    listen 443 ssl;
    server_name web.example.com;
    ssl_certificate /etc/ssl/web.pem;
    ssl_certificate_key /etc/ssl/web.key;
    location / { return 200 "web"; }
}
"#,
        check: |config| {
            let ssl_listeners = config.listeners.iter().filter(|l| l.port == 443).count();
            assert_eq!(ssl_listeners, 1, "both servers share one 443 listener");
            let policy_id = config
                .listeners
                .iter()
                .find(|l| l.port == 443)
                .unwrap()
                .tls_policy_ref
                .as_deref()
                .unwrap();
            let policy = config
                .tls_policies
                .iter()
                .find(|p| p.id == policy_id)
                .unwrap();
            let certs = policy.certificate_refs().count();
            assert!(certs >= 2, "SNI policy carries both certificates");
            assert_eq!(config.certificates.len(), 2);
        },
    },
    SurfaceCase {
        name: "ssl_verify_client with ssl_client_certificate",
        nginx: r#"
server {
    listen 443 ssl;
    server_name mtls.example.com;
    ssl_certificate /etc/ssl/mtls.pem;
    ssl_certificate_key /etc/ssl/mtls.key;
    ssl_verify_client optional;
    ssl_client_certificate /etc/ssl/ca.pem;
    location / { return 200 "ok"; }
}
"#,
        check: |config| {
            let policy = &config.tls_policies[0];
            let client_auth = policy.client_auth.as_ref().expect("client auth");
            assert_eq!(
                client_auth.mode,
                sdkwork_webserver_core::config::ClientAuthMode::Optional
            );
            assert_eq!(client_auth.ca_certificate_files.len(), 1);
        },
    },
    SurfaceCase {
        name: "http2 via listen flag and via http2 on;",
        nginx: r#"
server {
    listen 443 ssl http2;
    server_name h2flag.example.com;
    ssl_certificate /etc/ssl/a.pem;
    ssl_certificate_key /etc/ssl/a.key;
    location / { return 200 "ok"; }
}
server {
    listen 443 ssl;
    http2 on;
    server_name h2dir.example.com;
    ssl_certificate /etc/ssl/b.pem;
    ssl_certificate_key /etc/ssl/b.key;
    location / { return 200 "ok"; }
}
"#,
        check: |config| {
            let listeners = config
                .listeners
                .iter()
                .filter(|l| l.port == 443)
                .collect::<Vec<_>>();
            assert!(!listeners.is_empty());
            for listener in listeners {
                assert!(
                    listener.protocols.contains(&ListenerProtocol::Http2),
                    "ssl listeners must negotiate h2: {:?}",
                    listener.protocols
                );
            }
        },
    },
    SurfaceCase {
        name: "proxy_set_header: child level replaces the inherited array",
        nginx: r#"
http {
    proxy_set_header X-Http $scheme;
    upstream api { server 127.0.0.1:9001; }
    server {
        listen 80;
        server_name headers.example.com;
        location /inherits {
            proxy_pass http://api;
        }
        location /replaces {
            proxy_set_header X-Server $host;
            proxy_pass http://api;
        }
    }
}
"#,
        check: |config| {
            // nginx: proxy_set_header inherits from the previous level only
            // when the current level declares none; a child that declares any
            // directive replaces the whole inherited array.
            let mut proxies: Vec<(String, Vec<String>)> = config
                .resources
                .iter()
                .filter_map(|r| match r {
                    ResourceConfig::Proxy {
                        id,
                        request_set_headers,
                        ..
                    } => Some((id.clone(), request_set_headers.clone())),
                    _ => None,
                })
                .collect();
            proxies.sort_by(|left, right| left.0.cmp(&right.0));
            assert_eq!(proxies.len(), 2, "{proxies:?}");
            assert!(
                proxies[0].1.contains(&"X-Http $scheme".to_owned()),
                "{proxies:?}"
            );
            assert!(
                proxies[1].1.contains(&"X-Server $host".to_owned()),
                "{proxies:?}"
            );
            assert!(
                !proxies[1].1.contains(&"X-Http $scheme".to_owned()),
                "{proxies:?}"
            );
        },
    },
    SurfaceCase {
        name: "server-level gzip, return, and error_page materialize per host",
        nginx: r#"
server {
    listen 80;
    server_name contexts.example.com;
    gzip on;
    gzip_types text/plain;
    gzip_min_length 128;
    error_page 404 /notfound.html;
    error_page 416 =200 /notfound.html;
    return 200 "host-answer";
}
server {
    listen 80;
    server_name plain.example.com;
    location / { return 200 "plain"; }
}
"#,
        check: |config| {
            let find_host = |suffix: &str| {
                config
                    .virtual_hosts
                    .iter()
                    .find(|host| host.id.ends_with(suffix))
                    .unwrap_or_else(|| panic!("missing host {suffix}"))
            };
            // Server-level gzip resolves to a per-host compression policy.
            let contexts = find_host("contexts-example-com-80");
            let compression = contexts.compression.as_ref().expect("compression policy");
            assert!(compression.enabled);
            assert!(compression.types.iter().any(|value| value == "text/plain"));
            assert_eq!(compression.min_length, 128);
            // The other host inherits the app-level policy (no override).
            let plain = find_host("plain-example-com-80");
            assert!(plain.compression.is_none(), "{:?}", plain.compression);
            // error_page entries append in declaration order.
            assert_eq!(contexts.error_pages.len(), 2, "{:?}", contexts.error_pages);
            assert_eq!(contexts.error_pages[0].codes, vec![404]);
            assert_eq!(contexts.error_pages[0].uri, "/notfound.html");
            assert_eq!(contexts.error_pages[0].response_code, None);
            assert_eq!(contexts.error_pages[1].codes, vec![416]);
            assert_eq!(contexts.error_pages[1].response_code, Some(200));
            // Server-level return collapses the host to one catch-all route.
            assert_eq!(contexts.routes.len(), 1, "{:?}", contexts.routes);
            assert_eq!(contexts.routes[0].route_match.path, "/");
        },
    },
    SurfaceCase {
        name: "proxy_pass URI replacement: strip and targetUri",
        nginx: r#"
upstream api { server 127.0.0.1:9001; }
server {
    listen 80;
    server_name uri.example.com;
    location /api/ { proxy_pass http://api/; }
    location /v1/ { proxy_pass http://127.0.0.1:9002/api; }
    location /legacy/ { proxy_pass http://127.0.0.1:9003; }
}
"#,
        check: |config| {
            let entries = config
                .resources
                .iter()
                .filter_map(|r| match r {
                    ResourceConfig::Proxy {
                        upstream_ref,
                        target_uri,
                        ..
                    } => Some((upstream_ref.clone(), target_uri.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert!(entries.contains(&("api".to_owned(), Some("/".to_owned()))));
            assert!(
                entries.contains(&("literal-127-0-0-1-9002".to_owned(), Some("/api".to_owned())))
            );
            assert!(entries.contains(&("literal-127-0-0-1-9003".to_owned(), None)));
            let literal = config
                .upstreams
                .iter()
                .find(|u| u.id == "literal-127-0-0-1-9002")
                .unwrap();
            assert_eq!(literal.targets[0].url, "http://127.0.0.1:9002");
        },
    },
    SurfaceCase {
        name: "variable proxy_pass templates materialize as dynamicTarget",
        nginx: r#"
server {
    listen 80;
    server_name dyn.example.com;
    location / { proxy_pass http://$host:8080; }
}
"#,
        check: |config| {
            let proxy = config
                .resources
                .iter()
                .find_map(|r| match r {
                    ResourceConfig::Proxy { dynamic_target, .. } => dynamic_target.clone(),
                    _ => None,
                })
                .expect("dynamic target");
            assert_eq!(proxy, "http://$host:8080");
        },
    },
    SurfaceCase {
        name: "proxy_pass_request_headers off",
        nginx: r#"
server {
    listen 80;
    server_name hdrs.example.com;
    location / {
        proxy_pass_request_headers off;
        proxy_pass http://127.0.0.1:9001;
    }
}
"#,
        check: |config| {
            let proxy = config
                .resources
                .iter()
                .find_map(|r| match r {
                    ResourceConfig::Proxy {
                        proxy_pass_request_headers,
                        ..
                    } => Some(*proxy_pass_request_headers),
                    _ => None,
                })
                .unwrap();
            assert!(!proxy);
        },
    },
    SurfaceCase {
        name: "return forms: code, code+body, 3xx+url, bare URL (302)",
        nginx: r#"
server {
    listen 80;
    server_name ret.example.com;
    location = /a { return 204; }
    location = /b { return 200 "ok"; }
    location = /c { return 301 https://$host$request_uri; }
    location = /d { return /relative-target; }
    location = /e { return 404 "not here"; }
}
"#,
        check: |config| {
            let kinds = config
                .resources
                .iter()
                .map(|r| match r {
                    ResourceConfig::Respond { status, .. } => format!("respond-{status}"),
                    ResourceConfig::Redirect { status, .. } => format!("redirect-{status}"),
                    other => panic!("unexpected {other:?}"),
                })
                .collect::<Vec<_>>();
            assert!(kinds.contains(&"respond-204".to_owned()));
            assert!(kinds.contains(&"respond-200".to_owned()));
            assert!(kinds.contains(&"redirect-301".to_owned()));
            assert!(
                kinds.contains(&"redirect-302".to_owned()),
                "bare URL is a 302: {kinds:?}"
            );
            assert!(kinds.contains(&"respond-404".to_owned()));
        },
    },
    SurfaceCase {
        name: "root appends full path; alias replaces prefix; try_files SPA fallback",
        nginx: r#"
server {
    listen 80;
    server_name static.example.com;
    location /assets/ {
        root /srv/www;
        try_files $uri $uri/ /index.html;
    }
    location /files/ {
        alias /srv/data/;
        index index.html;
    }
}
"#,
        check: |config| {
            let statics = config
                .resources
                .iter()
                .filter_map(|r| match r {
                    ResourceConfig::Static {
                        root,
                        strip_prefix,
                        spa_fallback,
                        ..
                    } => Some((root.clone(), *strip_prefix, spa_fallback.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert!(statics.contains(&(
                "/srv/www".to_owned(),
                false,
                Some("index.html".to_owned())
            )));
            assert!(statics.contains(&("/srv/data/".to_owned(), true, None)));
        },
    },
    SurfaceCase {
        name: "location matchers: exact, ^~, prefix, ~, ~*",
        nginx: r#"
server {
    listen 80;
    server_name routes.example.com;
    location = /exact { return 200 "e"; }
    location ^~ /exclusive/ { return 200 "x"; }
    location /prefix/ { return 200 "p"; }
    location ~ ^/re/(.*)$ { return 200 "r"; }
    location ~* \.jpg$ { return 200 "j"; }
}
"#,
        check: |config| {
            let matches = config.virtual_hosts[0]
                .routes
                .iter()
                .map(|r| (r.route_match.path_type, r.route_match.path.clone()))
                .collect::<Vec<_>>();
            assert!(matches.contains(&(RoutePathType::Exact, "/exact".to_owned())));
            assert!(matches.contains(&(RoutePathType::PrefixExclusive, "/exclusive/".to_owned())));
            assert!(matches.contains(&(RoutePathType::Prefix, "/prefix/".to_owned())));
            assert!(matches.contains(&(RoutePathType::Regex, "^/re/(.*)$".to_owned())));
            assert!(matches.contains(&(RoutePathType::RegexIgnoreCase, "\\.jpg$".to_owned())));
        },
    },
    SurfaceCase {
        name: "rewrite last/break/redirect/permanent materialize",
        nginx: r#"
server {
    listen 80;
    server_name rw.example.com;
    location /old/ {
        rewrite ^/old/?(.*)$ /$1 last;
        rewrite ^/a$ /b break;
        rewrite ^/c$ /d redirect;
        rewrite ^/e$ /f permanent;
        proxy_pass http://127.0.0.1:9001;
    }
}
"#,
        check: |config| {
            let route = &config.virtual_hosts[0].routes[0];
            assert_eq!(route.rewrite.len(), 4);
            assert_eq!(route.rewrite[0].pattern, "^/old/?(.*)$");
            assert_eq!(route.rewrite[0].replacement, "/$1");
            assert_eq!(
                route.rewrite[0].flag,
                sdkwork_webserver_core::config::RewriteFlag::Last
            );
            assert_eq!(
                route.rewrite[1].flag,
                sdkwork_webserver_core::config::RewriteFlag::Break
            );
            assert_eq!(
                route.rewrite[2].flag,
                sdkwork_webserver_core::config::RewriteFlag::Redirect
            );
            assert_eq!(
                route.rewrite[3].flag,
                sdkwork_webserver_core::config::RewriteFlag::Permanent
            );
        },
    },
    SurfaceCase {
        name: "access allow/deny and limit_req and limit_conn and auth_basic",
        nginx: r#"
limit_req_zone $binary_remote_addr zone=one:10m rate=10r/s;
limit_conn_zone $binary_remote_addr zone=conn:10m;
server {
    listen 80;
    server_name guard.example.com;
    location /admin {
        allow 10.0.0.0/8;
        deny all;
        limit_req zone=one burst=20 nodelay;
        limit_conn conn 10;
        proxy_pass http://127.0.0.1:9001;
    }
}
"#,
        check: |config| {
            assert_eq!(config.limit_req_zones.len(), 1);
            assert_eq!(config.limit_conn_zones.len(), 1);
            let route = &config.virtual_hosts[0].routes[0];
            assert_eq!(route.access.len(), 2);
            assert_eq!(
                route.access[0].action,
                sdkwork_webserver_core::config::AccessAction::Allow
            );
            assert_eq!(route.access[0].network, "10.0.0.0/8");
            assert_eq!(route.limit_req.len(), 1);
            assert_eq!(route.limit_req[0].burst, 20);
            assert!(route.limit_req[0].nodelay);
            assert_eq!(route.limit_conn.len(), 1);
            assert_eq!(route.limit_conn[0].max_connections, 10);
        },
    },
    SurfaceCase {
        name: "sub_filter family and secure_link family materialize",
        nginx: r#"
server {
    listen 80;
    server_name filters.example.com;
    location / {
        sub_filter_once off;
        sub_filter_types text/html application/xhtml+xml;
        sub_filter "old" "new";
        sub_filter_last_modified on;
        proxy_pass http://127.0.0.1:9001;
    }
    location /links {
        secure_link $arg_st;
        secure_link_md5 "$secure_link_expires$uri$remote_addr secret";
        secure_link_expires $arg_e;
        proxy_pass http://127.0.0.1:9002;
    }
}
"#,
        check: |config| {
            let routes = &config.virtual_hosts[0].routes;
            let sub = routes[0].sub_filter.as_ref().expect("sub filter");
            assert!(!sub.once);
            assert!(sub.last_modified);
            assert_eq!(sub.rules.len(), 1);
            assert_eq!(sub.rules[0].from, "old");
            assert_eq!(sub.rules[0].to, "new");
            let link = routes[1].secure_link.as_ref().expect("secure link");
            match link {
                sdkwork_webserver_core::config::SecureLinkMode::Md5 {
                    argument,
                    expires_argument,
                    ..
                } => {
                    assert_eq!(argument, "st");
                    assert_eq!(expires_argument.as_deref(), Some("e"));
                }
                other => panic!("expected md5 mode, got {other:?}"),
            }
        },
    },
    SurfaceCase {
        name: "secure_link_secret materializes",
        nginx: r#"
server {
    listen 80;
    server_name secret.example.com;
    location /s {
        secure_link_secret s3cret;
        proxy_pass http://127.0.0.1:9001;
    }
}
"#,
        check: |config| {
            let link = config.virtual_hosts[0].routes[0]
                .secure_link
                .as_ref()
                .unwrap();
            match link {
                sdkwork_webserver_core::config::SecureLinkMode::Secret { secret } => {
                    assert_eq!(secret, "s3cret");
                }
                other => panic!("expected secret mode, got {other:?}"),
            }
        },
    },
    SurfaceCase {
        name: "gzip + limit_req_zone + proxy_cache_path at http level",
        nginx: r#"
http {
    gzip on;
    gzip_types text/plain application/json;
    gzip_min_length 1k;
    limit_req_zone $binary_remote_addr zone=one:10m rate=1r/s;
    proxy_cache_path /var/cache/nginx levels=1:2 keys_zone=cache:10m inactive=5m max_size=1g;
    server {
        listen 80;
        server_name http.example.com;
        location / {
            proxy_cache cache;
            proxy_cache_key "$host$request_uri$cookie_session";
            proxy_cache_valid 200 5m;
            proxy_cache_use_stale error timeout;
            proxy_pass http://127.0.0.1:9001;
        }
    }
}
"#,
        check: |config| {
            assert!(config.gzip.enabled);
            assert_eq!(config.gzip.types, vec!["text/plain", "application/json"]);
            assert_eq!(config.gzip.min_length, 1024);
            assert_eq!(config.limit_req_zones[0].name, "one");
            assert!(config.proxy_cache.enabled);
            assert!(config
                .proxy_cache
                .disk_path
                .as_deref()
                .unwrap()
                .contains("var/cache/nginx"));
            assert_eq!(config.proxy_cache.default_ttl_seconds, 300);
            let route = &config.virtual_hosts[0].routes[0];
            assert_eq!(
                route.proxy_cache_key.as_deref(),
                Some("$host$request_uri$cookie_session")
            );
        },
    },
    SurfaceCase {
        name: "proxy_cache_key inherits server scope and map variables",
        nginx: r#"
http {
    map $cookie_session $cache_identity {
        default $cookie_session;
    }
    server {
        listen 80;
        server_name cache-key.example.com;
        proxy_cache_key "$scheme$host$request_uri$cache_identity";
        location / {
            proxy_cache cache;
            proxy_pass http://127.0.0.1:9001;
        }
        location /public {
            proxy_cache_key "$request_uri";
            proxy_cache cache;
            proxy_pass http://127.0.0.1:9001;
        }
    }
}
"#,
        check: |config| {
            let routes = &config.virtual_hosts[0].routes;
            assert_eq!(
                routes[0].proxy_cache_key.as_deref(),
                Some("$scheme$host$request_uri$cache_identity")
            );
            assert_eq!(routes[1].proxy_cache_key.as_deref(), Some("$request_uri"));
        },
    },
    SurfaceCase {
        name: "client_max_body_size materializes limits",
        nginx: r#"
server {
    listen 80;
    server_name body.example.com;
    client_max_body_size 10m;
    location / { return 200 "ok"; }
}
"#,
        check: |config| {
            assert_eq!(config.limits.max_request_body_bytes, 10 * 1024 * 1024);
        },
    },
    SurfaceCase {
        name: "proxy_ssl upstream TLS materializes",
        nginx: r#"
upstream secure { server https://127.0.0.1:9443; }
server {
    listen 80;
    server_name upstream-tls.example.com;
    location / {
        proxy_ssl_verify on;
        proxy_ssl_trusted_certificate ca.pem;
        proxy_ssl_certificate client.pem;
        proxy_ssl_certificate_key client.key;
        proxy_ssl_server_name on;
        proxy_pass https://secure;
    }
}
"#,
        check: |config| {
            let upstream = config.upstreams.iter().find(|u| u.id == "secure").unwrap();
            let tls = upstream.tls.as_ref().expect("upstream tls");
            assert_eq!(
                tls.trust_mode,
                sdkwork_webserver_core::config::UpstreamTlsTrustMode::Custom
            );
            assert_eq!(tls.ca_certificate_files, vec!["ca.pem"]);
            assert_eq!(tls.client_certificate_file.as_deref(), Some("client.pem"));
        },
    },
    SurfaceCase {
        name: "set_real_ip_from materializes listener trustedProxy",
        nginx: r#"
server {
    listen 80;
    server_name realip.example.com;
    set_real_ip_from 10.0.0.0/8;
    set_real_ip_from 192.168.1.1;
    real_ip_header X-Forwarded-For;
    real_ip_recursive on;
    location / { return 200 "ok"; }
}
"#,
        check: |config| {
            let trusted = config.listeners[0]
                .trusted_proxy
                .as_ref()
                .expect("trusted proxy");
            assert_eq!(trusted.trusted_cidrs.len(), 2);
            assert!(trusted.recursive);
        },
    },
    SurfaceCase {
        name: "add_header materializes ordered nginx response headers",
        nginx: r#"
server {
    listen 80;
    server_name headers.example.com;
    add_header X-Frame-Options SAMEORIGIN always;
    add_header X-Content-Type-Options nosniff;
    add_header Strict-Transport-Security "max-age=63072000";
    add_header X-Custom "custom-value";
    location / { return 200 "ok"; }
}
"#,
        check: |config| {
            // nginx `add_header` is an ordered response-header policy with its
            // own status gating, not a set of dedicated security-header
            // fields: promoting it would apply every header to every status
            // (the dedicated fields are unconditional), while nginx skips a
            // non-`always` field on 4xx/5xx. Declaration order, duplicates, and
            // the `always` flag must therefore survive materialization.
            let security = config.virtual_hosts[0]
                .security_headers
                .as_ref()
                .expect("response headers");
            // The runtime's unconditional nosniff default is a runtime-native
            // security policy, not an imported nginx declaration; the mapping
            // pins it off so an nginx `add_header` array is the only source.
            assert!(!security.x_content_type_options);
            let headers = &security.custom_headers;
            let names = headers
                .iter()
                .map(|header| header.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                names,
                vec![
                    "X-Frame-Options",
                    "X-Content-Type-Options",
                    "Strict-Transport-Security",
                    "X-Custom",
                ]
            );
            assert!(headers[0].always);
            assert!(!headers[1].always);
            assert_eq!(headers[2].value, "max-age=63072000");
            assert_eq!(headers[3].value, "custom-value");
        },
    },
    SurfaceCase {
        name: "add_header inherits from http and is replaced at server and location",
        nginx: r#"
http {
    add_header X-Http-Level http;
    add_header X-Http-Always http-always always;
    server {
        listen 80;
        server_name inherit.example.com;
        location / { return 200 "ok"; }
    }
    server {
        listen 80;
        server_name replace.example.com;
        add_header X-Server-Level srv;
        location / {
            add_header X-Location-Level loc;
            return 200 "ok";
        }
        location /inherit/ { return 200 "ok"; }
    }
}
"#,
        check: |config| {
            let inherit = config
                .virtual_hosts
                .iter()
                .find(|host| {
                    host.server_names
                        .iter()
                        .any(|name| name == "inherit.example.com")
                })
                .expect("inheriting host");
            let headers = &inherit
                .security_headers
                .as_ref()
                .expect("inherited response headers")
                .custom_headers;
            assert_eq!(
                headers
                    .iter()
                    .map(|header| (header.name.as_str(), header.always))
                    .collect::<Vec<_>>(),
                vec![("X-Http-Level", false), ("X-Http-Always", true)]
            );
            let replace = config
                .virtual_hosts
                .iter()
                .find(|host| {
                    host.server_names
                        .iter()
                        .any(|name| name == "replace.example.com")
                })
                .expect("replacing host");
            assert_eq!(
                replace
                    .security_headers
                    .as_ref()
                    .expect("server policy")
                    .custom_headers
                    .iter()
                    .map(|header| header.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["X-Server-Level"]
            );
            let location_route = replace
                .routes
                .iter()
                .find(|route| route.route_match.path == "/")
                .expect("location route");
            assert_eq!(
                location_route
                    .response_headers
                    .iter()
                    .map(|header| header.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["X-Location-Level"]
            );
            let inherit_route = replace
                .routes
                .iter()
                .find(|route| route.route_match.path == "/inherit/")
                .expect("inheriting route");
            assert!(inherit_route.response_headers.is_empty());
        },
    },
    SurfaceCase {
        name: "stream: literal tcp, upstream tcp, ssl_preread, udp, proxy_protocol",
        nginx: r#"
stream {
    upstream tcp_backend {
        server 127.0.0.1:19000;
        least_conn;
    }
    server {
        listen 5100;
        proxy_pass 127.0.0.1:15100;
        proxy_timeout 30s;
        proxy_protocol on;
    }
    server {
        listen 5101;
        proxy_pass tcp_backend;
    }
    server {
        listen 5102;
        ssl_preread on;
        proxy_pass 127.0.0.1:15102;
    }
    server {
        listen 5103 udp reuseport;
        proxy_pass 127.0.0.1:15103;
    }
}
"#,
        check: |config| {
            assert_eq!(config.streams.len(), 4);
            let plain = config.streams.iter().find(|s| s.port == 5100).unwrap();
            assert!(plain.proxy_protocol);
            assert_eq!(plain.proxy_timeout_ms, 30_000);
            let upstream_target = config.streams.iter().find(|s| s.port == 5101).unwrap();
            assert!(matches!(
                upstream_target.target,
                Some(sdkwork_webserver_core::config::StreamTargetConfig::Upstream { .. })
            ));
            let preread = config.streams.iter().find(|s| s.port == 5102).unwrap();
            assert_eq!(preread.tls, Some(StreamTlsMode::Preread));
            let udp = config.streams.iter().find(|s| s.port == 5103).unwrap();
            assert_eq!(
                udp.protocol,
                sdkwork_webserver_core::config::StreamProtocol::Udp
            );
        },
    },
    SurfaceCase {
        name: "stream ssl terminate with client auth",
        nginx: r#"
stream {
    server {
        listen 5110 ssl;
        proxy_pass 127.0.0.1:15110;
        ssl_certificate /etc/ssl/s.pem;
        ssl_certificate_key /etc/ssl/s.key;
        ssl_verify_client on;
        ssl_client_certificate /etc/ssl/ca.pem;
    }
}
"#,
        check: |config| {
            let stream = &config.streams[0];
            let StreamTlsMode::Terminate {
                certificate_ref,
                client_auth,
            } = stream.tls.as_ref().unwrap()
            else {
                panic!("expected terminate mode");
            };
            assert!(!certificate_ref.is_empty());
            let client_auth = client_auth.as_ref().expect("stream client auth");
            assert_eq!(
                client_auth.mode,
                sdkwork_webserver_core::config::ClientAuthMode::Required
            );
            assert_eq!(client_auth.ca_certificate_files.len(), 1);
        },
    },
    SurfaceCase {
        name: "multiple stream listen materializes one stream per listen",
        nginx: r#"
stream {
    server {
        listen 5120;
        listen 5121;
        proxy_pass 127.0.0.1:15120;
    }
}
"#,
        check: |config| {
            let ports = config.streams.iter().map(|s| s.port).collect::<Vec<_>>();
            assert_eq!(ports, vec![5120, 5121]);
        },
    },
    SurfaceCase {
        // The nginx plane and the JSON plane must describe the same endpoint:
        // `location ^~ /.well-known/acme-challenge/ { root X; }` is the
        // artifact-side spelling of `"acmeHttp01": {"webroot": "X"}`. It is a
        // listener property (narrow precedence, exact token path), never an
        // ordinary static route.
        name: "acme http-01 challenge location declares the listener webroot",
        nginx: r#"
upstream shell {
    server 127.0.0.1:3800;
}
server {
    listen 443 ssl;
    listen 80;
    server_name server.sdkwork.com;
    ssl_certificate /etc/sdkwork/certs/letsencrypt/sdkwork.com/fullchain.pem;
    ssl_certificate_key /etc/sdkwork/certs/letsencrypt/sdkwork.com/privkey.pem;
    location ^~ /.well-known/acme-challenge/ {
        root /var/lib/sdkwork/webserver/acme-webroot;
    }
    location / {
        proxy_pass http://shell;
        proxy_set_header Host $host;
    }
}
"#,
        check: |config| {
            assert_eq!(config.listeners.len(), 2);
            for listener in &config.listeners {
                let acme = listener
                    .acme_http_01
                    .as_ref()
                    .expect("both listeners of the edge serve the challenge namespace");
                assert_eq!(acme.webroot, "/var/lib/sdkwork/webserver/acme-webroot");
            }
            assert!(
                !config.resources.iter().any(|resource| matches!(
                    resource,
                    ResourceConfig::Static { root, .. }
                        if root == "/var/lib/sdkwork/webserver/acme-webroot"
                )),
                "the challenge namespace must not also become a static route"
            );
        },
    },
];

/// Every fail-closed form with the diagnostic fragment it must produce.
const FAIL_CLOSED: &[(&str, &str, &str)] = &[
    ("named location chain", "root /srv/www;\n    location / { try_files $uri @a; }\n    location @a { try_files $uri @b; }\n    location @b { root /srv; }", "internal redirect depth bound"),
    ("invalid regex-like server_name", "server_name *lead.example.com;", "not a supported nginx form"),
    ("embedded wildcard server_name", "server_name www.*.example.com;", "not a supported nginx form"),
    ("empty hostname form", "server_name \"\";", "empty `server_name"),
    ("return 444", "location / { return 444; }", "return 444"),
    ("variable return body", "location / { return 200 \"$upstream_addr\"; }", "uses variables the runtime does not expand"),
    // `=code` fallbacks are accepted since the runtime maps them to a static
    // resource without a SPA fallback (with `root`); without any root the
    // location fails closed on the serving-behavior rule.
    ("try_files =code fallback without a root", "location / { try_files $uri =404; }", "exactly one of"),
    ("try_files @named with serving", "location / { try_files $uri @x; proxy_pass http://127.0.0.1:9001; }", "not a declared named location"),
    // Literal intermediate probes are nginx-standard and accepted; the
    // rejection path covers non-`$uri`/non-literal probes (unit-tested). The
    // fixture below fails closed on the serving-behavior rule (no root).
    ("try_files intermediate literal without a root", "location / { try_files /fixed $uri /index.html; }", "exactly one of"),
    ("unix proxy_pass", "location / { proxy_pass http://unix:/tmp/sock; }", "unix:"),
    ("proxy_pass non-http scheme", "location / { proxy_pass ftp://127.0.0.1:21; }", "must be http(s)://"),
    ("proxy_pass URI query", "location / { proxy_pass http://127.0.0.1:9001/?a=1; }", "query strings"),
    ("proxy_pass undefined upstream", "location / { proxy_pass http://missing; }", "undefined upstream"),
    ("proxy_ssl verify off", "location / { proxy_ssl_verify off; proxy_pass https://127.0.0.1:9443; }", "proxy_ssl_verify off"),
    ("proxy_ssl server_name off", "location / { proxy_ssl_server_name off; proxy_pass https://127.0.0.1:9443; }", "proxy_ssl_server_name off"),
    ("proxy_ssl custom name", "location / { proxy_ssl_name api.internal; proxy_pass https://127.0.0.1:9443; }", "custom upstream SNI name"),
    ("proxy_ssl absolute path", "location / { proxy_ssl_verify on; proxy_ssl_trusted_certificate /etc/ssl/ca.pem; proxy_pass https://127.0.0.1:9443; }", "must be relative"),
    ("proxy_ssl cert without key", "location / { proxy_ssl_certificate c.pem; proxy_pass https://127.0.0.1:9443; }", "requires `proxy_ssl_certificate_key`"),
    ("proxy_ssl on http target", "location / { proxy_ssl_verify on; proxy_pass http://127.0.0.1:9001; }", "require an `https://`"),
    ("real_ip unsupported header", "real_ip_header X-Real-IP;", "X-Forwarded-For"),
    ("invalid client_max_body_size", "client_max_body_size huge;", "invalid client_max_body_size"),
    ("proxy_cache undefined zone", "proxy_cache nope;", "undefined cache zone"),
    ("limit_req undefined zone", "location / { limit_req zone=nope; proxy_pass http://127.0.0.1:9001; }", "undefined zone"),
    ("limit_conn undefined zone", "location / { limit_conn nope 10; proxy_pass http://127.0.0.1:9001; }", "undefined zone"),
    ("auth_basic_user_file without auth_basic", "location / { auth_basic_user_file /etc/nginx/htpasswd; return 200 \"ok\"; }", "requires `auth_basic`"),
    ("ssl_verify_client without CA", "listen 443 ssl; ssl_certificate /etc/ssl/x.pem; ssl_certificate_key /etc/ssl/x.key; ssl_verify_client on; location / { return 200 \"ok\"; }", "requires ssl_client_certificate"),
    ("ssl_client_certificate without verify", "listen 443 ssl; ssl_certificate /etc/ssl/x.pem; ssl_certificate_key /etc/ssl/x.key; ssl_client_certificate /etc/ssl/ca.pem; location / { return 200 \"ok\"; }", "requires ssl_verify_client"),
    ("ssl listen without certificate", "listen 443 ssl;", "declares no ssl_certificate"),
    ("alias regex location", "location ~ ^/x { alias /srv/data/; }", "regex location match"),
    ("alias gluing", "location /static/ { alias /srv/data; }", "trailing slash"),
    ("multiple serving behaviors", "location / { root /srv/www; proxy_pass http://127.0.0.1:9001; }", "exactly one of"),
    ("unknown rewrite flag", "location / { rewrite ^/x$ /y if_not_supported; proxy_pass http://127.0.0.1:9001; }", "rewrite flag"),

    ("http listen proxy_protocol", "listen 80 proxy_protocol;", "trusted source CIDRs"),
    ("location without match", "location { return 200 \"ok\"; }", "requires a match path"),
    ("proxy_pass_request_headers bad value", "location / { proxy_pass_request_headers maybe; proxy_pass http://127.0.0.1:9001; }", "accepts on|off"),
    ("sub_filter_once bad value", "location / { sub_filter_once maybe; return 200 \"ok\"; }", "accepts on|off"),
    ("ssl_verify_client bad value", "ssl_verify_client maybe;", "accepts on|optional|off"),
    ("http2 bad value", "http2 maybe;", "accepts on|off"),
    ("listen unsupported parameter", "listen 80 fancy=1;", "unsupported listen parameter"),
];

/// Stock `nginx.conf` tuning directives that must be accepted (runtime owns
/// the corresponding behavior).
const STOCK_ACCEPTED: &[(&str, &str, &str)] = &[
    ("main process", "main", "user nginx;\nworker_processes auto;\npid /run/nginx.pid;\nworker_rlimit_nofile 65535;\ndaemon off;\nmaster_process on;\nworker_priority -5;\nworker_cpu_affinity auto;\nworker_shutdown_timeout 10s;\nenv FOO;\npcre_jit on;\nssl_engine dynamic;\ntimer_resolution 100ms;\nlock_file /var/lock/nginx.lock;\nworker_rlimit_core 1g;\nworking_directory /var/cache/nginx;"),
    ("events", "main", "events { worker_connections 1024; use epoll; multi_accept on; accept_mutex off; accept_mutex_delay 500ms; }"),
    ("http tuning", "http", "server_names_hash_bucket_size 64;\ntypes_hash_max_size 2048;\ntypes_hash_bucket_size 64;\nvariables_hash_max_size 1024;\nmap_hash_max_size 2048;\nproxy_headers_hash_max_size 512;\nclient_header_buffer_size 1k;\nlarge_client_header_buffers 4 8k;\nclient_body_buffer_size 16k;\nclient_body_timeout 60s;\nclient_header_timeout 60s;\nsend_timeout 60s;\nkeepalive_timeout 75;\nkeepalive_requests 1000;\nkeepalive_disable msie6;\nlingering_timeout 5s;\nlingering_time 30s;\nlingering_close off;\nconnection_pool_size 320;\nrequest_pool_size 4k;\noutput_buffers 2 32k;\npostpone_output 1460;\nread_ahead 0;\nsendfile on;\nsendfile_max_chunk 1m;\ntcp_nopush on;\ntcp_nodelay on;\nserver_tokens off;\nmerge_slashes on;\nunderscores_in_headers on;\nignore_invalid_headers on;\nlog_not_found off;\nreset_timedout_connection on;\nopen_file_cache max=1000 inactive=20s;\nopen_file_cache_valid 30s;\nopen_file_cache_min_uses 2;\nmsie_padding off;\nchunked_transfer_encoding on;\nmax_ranges 1;\nabsolute_redirect off;\nport_in_redirect off;\nserver_name_in_redirect off;\nrecursive_error_pages on;\nlog_subrequest on;\ndirectio 4m;\ndirectio_alignment 512;\nerror_page 500 502 503 504 /50x.html;\nexpires 1d;\netag off;\nif_modified_since before;\ncharset utf-8;\ncharset_types text/html text/xml;\nsource_charset utf-8;\ndefault_type application/octet-stream;\nmap $http_user_agent $mobile { default 0; ~*iphone 1; }\nlog_format main escape=json '$remote_addr $request';\naccess_log /var/log/nginx/access.log main buffer=32k flush=5m;\nerror_log /var/log/nginx/error.log warn;"),
    ("http proxy tuning", "http", "proxy_http_version 1.1;\nproxy_buffering off;\nproxy_request_buffering off;\nproxy_buffer_size 4k;\nproxy_buffers 8 4k;\nproxy_connect_timeout 5s;\nproxy_read_timeout 60s;\nproxy_send_timeout 60s;\nproxy_intercept_errors on;\nproxy_next_upstream error timeout;\nproxy_redirect default;\nproxy_hide_header X-Foo;\nproxy_pass_header X-Bar;\nproxy_temp_path /var/cache/nginx/temp;\nproxy_max_temp_file_size 1g;\nproxy_temp_file_write_size 8k;\nproxy_send_lowat 0;\nproxy_ssl_protocols TLSv1.2 TLSv1.3;\nproxy_ssl_ciphers HIGH;\nproxy_ssl_session_reuse on;\nproxy_ssl_verify_depth 2;"),
    ("gzip tuning", "http", "gzip_comp_level 6;\ngzip_vary on;\ngzip_proxied any;\ngzip_disable \"msie6\";\ngzip_static on;\ngzip_http_version 1.1;\ngzip_buffers 16 8k;\ngzip_window 512k;"),
    ("server tuning", "server", "keepalive_timeout 65;\nclient_max_body_size 1m;\nssl_protocols TLSv1.2 TLSv1.3;\nssl_prefer_server_ciphers on;\nssl_session_cache shared:SSL:10m;\nssl_session_timeout 10m;\nssl_session_tickets on;\nssl_ciphers HIGH:!aNULL;\nssl_verify_depth 3;\nssl_dhparam /etc/ssl/dhparam.pem;\nssl_ecdh_curve auto;\nssl_trusted_certificate /etc/ssl/chain.pem;\nssl_stapling on;\nssl_stapling_verify on;\nssl_conf_command Options PrioritizeChaCha;\nssl_buffer_size 4k;\nautoindex off;\nadd_header X-Extra \"1\";\nlimit_conn_status 429;\nlimit_conn_log_level warn;\nlimit_req_status 429;\nlimit_req_log_level warn;"),
    ("location tuning", "location", "proxy_read_timeout 30s;\nproxy_send_timeout 30s;\nproxy_connect_timeout 3s;\nproxy_buffering off;\nproxy_request_buffering off;\nproxy_redirect default;\nproxy_http_version 1.1;\nclient_body_timeout 30s;\nclient_header_timeout 30s;\nkeepalive_timeout 30s;\nsend_timeout 30s;\nlog_not_found off;\naccess_log off;\nopen_file_cache max=100;\nexpires 7d;\netag on;\nautoindex off;"),
];

#[test]
fn auth_basic_off_disables_inherited_auth_with_real_htpasswd() {
    let directory = tempfile::tempdir().expect("temp dir");
    std::fs::write(
        directory.path().join("htpasswd"),
        "alice:{SHA}5en6G6MezRroT3XKqkdPOmY/BfQ=\n",
    )
    .unwrap();
    let parsed = parse_nginx_config(
        &format!(
            r#"
server {{
    listen 80;
    server_name auth.example.com;
    auth_basic "Realm";
    auth_basic_user_file {};
    location /public {{
        auth_basic off;
        return 200 "open";
    }}
    location /private {{ return 200 "closed"; }}
}}
"#,
            nginx_path(&directory.path().join("htpasswd"))
        ),
        Path::new("site.conf"),
    )
    .expect("parse");
    let config =
        materialize_nginx_app_default(&parsed, directory.path(), "auth").expect("materialize");
    let routes = &config.virtual_hosts[0].routes;
    assert!(
        routes[0].auth_basic.is_none(),
        "auth_basic off must disable"
    );
    assert!(
        routes[1].auth_basic.is_some(),
        "inherited auth_basic applies"
    );
    assert_eq!(routes[1].auth_basic.as_ref().unwrap().users.len(), 1);
}

#[test]
fn every_supported_directive_family_materializes() {
    for case in SURFACE {
        let config = materialize_ok(case.nginx);
        // Surface the case name on failure: a panic inside the check fn
        // otherwise reports only the line, not which surface drifted.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (case.check)(&config);
        }))
        .unwrap_or_else(|panic| {
            let detail = panic
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| "non-string panic".to_owned());
            panic!("surface case '{}' failed: {detail}", case.name);
        });
    }
}

/// The nginx plane must reach the same compiled listener endpoint the JSON
/// plane reaches.
///
/// This is the assertion that the deployment artifact can actually issue a
/// certificate: materializing the challenge location is only half of it — the
/// compiled app has to expose the webroot for the listener, because that is
/// what the data plane reads when the CA fetches
/// `/.well-known/acme-challenge/<token>`. The listener is plaintext because
/// HTTP-01 is served over plaintext HTTP, which is also the shape the container
/// entrypoint generates.
#[test]
fn an_nginx_challenge_location_compiles_into_a_servable_listener_webroot() {
    let directory = TempDir::new().expect("create temp directory");
    let webroot = directory.path().join("acme-webroot");
    std::fs::create_dir_all(&webroot).expect("create webroot");
    let config = directory.path().join("product-edge-nginx.conf");
    std::fs::write(
        &config,
        format!(
            r#"
upstream shell {{
    server 127.0.0.1:3800;
}}
server {{
    listen 8080;
    server_name server.example.com;
    location ^~ /.well-known/acme-challenge/ {{
        root {webroot};
    }}
    location / {{
        proxy_pass http://shell;
        proxy_set_header Host $host;
    }}
}}
"#,
            webroot = nginx_path(&webroot),
        ),
    )
    .expect("write config");

    let compiled = WebServerConfigLoader::new()
        .load_and_compile(
            &config,
            &ConfigLoadOptions::with_format(ConfigFormat::NginxConf),
        )
        .expect("compile nginx config");
    let listener = compiled
        .config()
        .listeners
        .iter()
        .find(|listener| listener.port == 8080)
        .expect("the plaintext listener the CA reaches");
    assert_eq!(
        listener
            .acme_http_01
            .as_ref()
            .map(|acme| acme.webroot.as_str()),
        Some(nginx_path(&webroot).as_str())
    );
    let served = compiled
        .acme_webroot(&listener.id)
        .expect("the compiled app exposes the challenge webroot for the listener");
    assert_eq!(
        std::fs::canonicalize(served).expect("canonical webroot"),
        std::fs::canonicalize(&webroot).expect("canonical expected webroot"),
        "the compiled webroot must be the directory the certificate worker writes into"
    );
}

/// Fail-closed forms that live at the http level (upstream blocks).
const FAIL_CLOSED_HTTP: &[(&str, &str, &str)] = &[
    (
        "unix upstream target",
        "upstream u { server unix:/tmp/sock; }",
        "unix:",
    ),
    (
        "upstream unknown parameter",
        "upstream u { server 127.0.0.1:9001 resolve; }",
        "unsupported upstream server parameter",
    ),
    (
        "upstream without targets",
        "upstream empty { keepalive 4; }",
        "no server targets",
    ),
    (
        "upstream hash unsupported key",
        "upstream u { hash $http_user_agent; server 127.0.0.1:9001; }",
        "unsupported hash key",
    ),
    (
        "gzip invalid value",
        "gzip maybe;",
        "unsupported gzip value",
    ),
];

#[test]
fn every_fail_closed_form_produces_a_precise_diagnostic() {
    for (name, body, expected) in FAIL_CLOSED {
        // The synthetic host keeps the case isolated; sanitize every
        // non-DNS character so only the fixture body under test can fail.
        let host: String = name
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let text = format!(
            "server {{\n    listen 80;\n    server_name fail-{host}.example.com;\n    {body}\n}}\n"
        );
        materialize_err(&text, expected);
    }
    for (name, body, expected) in FAIL_CLOSED_HTTP {
        let text = format!(
            "http {{\n    {body}\n    server {{\n        listen 80;\n        server_name fail-{}.example.com;\n        location / {{ return 200 \"ok\"; }}\n    }}\n}}\n",
            name.replace(' ', "-")
        );
        materialize_err(&text, expected);
    }
}

/// Fail-closed forms that live in the stream context.
const FAIL_CLOSED_STREAM: &[(&str, &str, &str)] = &[
    (
        "stream proxy_protocol v2",
        "proxy_protocol v2;",
        "proxy_protocol v2",
    ),
    // `listen … proxy_protocol` is implemented by the bounded stream plane
    // (Wave 7E): the inbound header is parsed and only trusted as a source
    // address under `set_real_ip_from`, exactly like nginx. The fail-closed
    // form that remains is a TLS listen without certificate material.
    (
        "stream listen ssl without certificate",
        "listen 5100 ssl;",
        "requires ssl_certificate",
    ),
    (
        "stream listen unsupported parameter",
        "listen 5100 fancy=1;",
        "unsupported stream listen parameter",
    ),
];

#[test]
fn every_stream_fail_closed_form_produces_a_precise_diagnostic() {
    for (_name, body, expected) in FAIL_CLOSED_STREAM {
        let text = format!(
            "stream {{\n    server {{\n        listen 5100;\n        {body}\n        proxy_pass 127.0.0.1:15100;\n    }}\n}}\n",
        );
        materialize_err(&text, expected);
    }
}

/// Fail-closed forms that are whole top-level configurations.
const FAIL_CLOSED_TOP: &[(&str, &str, &str)] = &[
    (
        "multiple http blocks",
        "http { } http { }",
        "multiple `http` blocks",
    ),
    (
        "multiple stream blocks",
        "stream { } stream { }",
        "multiple `stream` blocks",
    ),
    (
        "top-level unknown directive",
        "load_module modules/ngx_http_foo_module.so;",
        "unsupported directive `load_module`",
    ),
    (
        "empty mail context",
        "mail { }",
        "no `server`, `stream`, or `mail` blocks",
    ),
    (
        "no server blocks",
        "http { limit_req_zone $binary_remote_addr zone=z:1m rate=1r/s; }",
        "no `server`, `stream`, or `mail` blocks",
    ),
    (
        "server without location",
        "server { listen 80; server_name x.example.com; }",
        "at least one location",
    ),
    (
        "server without server_name",
        "server { listen 80; location / { return 200 \"ok\"; } }",
        "requires server_name",
    ),
];

#[test]
fn every_top_level_fail_closed_form_produces_a_precise_diagnostic() {
    for (_name, body, expected) in FAIL_CLOSED_TOP {
        materialize_err(body, expected);
    }
}

#[test]
fn stock_nginx_conf_tuning_is_accepted_end_to_end() {
    for &(name, context, tuning) in STOCK_ACCEPTED {
        let host = format!("stock-{}.example.com", name.replace(' ', "-"));
        let text = match context {
            "main" => format!(
                "{tuning}\nhttp {{\n    server {{\n        listen 80;\n        server_name {host};\n        location / {{ return 200 \"ok\"; }}\n    }}\n}}\n"
            ),
            "http" => format!(
                "http {{\n    {tuning}\n    server {{\n        listen 80;\n        server_name {host};\n        location / {{ return 200 \"ok\"; }}\n    }}\n}}\n"
            ),
            "server" => format!(
                "http {{\n    server {{\n        listen 80;\n        server_name {host};\n        {tuning}\n        location / {{ return 200 \"ok\"; }}\n    }}\n}}\n"
            ),
            "location" => format!(
                "http {{\n    server {{\n        listen 80;\n        server_name {host};\n        location / {{\n            {tuning}\n            return 200 \"ok\";\n        }}\n    }}\n}}\n"
            ),
            other => panic!("unknown stock context {other}"),
        };
        let config = materialize_ok(&text);
        assert_eq!(config.virtual_hosts.len(), 1, "{name}");
    }
}

#[test]
fn full_nginx_conf_round_trip_combines_the_whole_surface() {
    let directory = tempfile::tempdir().expect("temp dir");
    std::fs::write(directory.path().join("ca.pem"), "ca").unwrap();
    std::fs::write(directory.path().join("client.pem"), "cert").unwrap();
    std::fs::write(directory.path().join("client.key"), "key").unwrap();
    std::fs::write(
        directory.path().join("htpasswd"),
        "alice:{SHA}5en6G6MezRroT3XKqkdPOmY/BfQ=\n",
    )
    .unwrap();
    let cache = directory.path().join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let text = format!(
        r#"
user nginx;
worker_processes auto;
events {{ worker_connections 1024; }}
http {{
    include {mime};
    gzip on;
    gzip_types text/plain application/json;
    limit_req_zone $binary_remote_addr zone=one:10m rate=10r/s;
    proxy_cache_path {cache} levels=1:2 keys_zone=cache:10m inactive=5m;
    proxy_set_header X-Http-Level $scheme;

    upstream api {{
        least_conn;
        server https://127.0.0.1:9001 weight=2;
        server https://127.0.0.1:9002 backup;
        keepalive 32;
    }}

    server {{
        listen 80;
        listen [::]:80;
        server_name full.example.com *.example.com;
        client_max_body_size 20m;
        location /api/ {{
            limit_req zone=one burst=10 nodelay;
            auth_basic "Restricted";
            auth_basic_user_file {htpasswd};
            proxy_set_header Host $host;
            proxy_pass http://api/;
        }}
        location = /healthz {{ return 200 "ok"; }}
        location /old/ {{ return 301 https://$host$request_uri; }}
        location /static/ {{
            root /srv/www;
            try_files $uri $uri/ /index.html;
        }}
        location /files/ {{
            alias /srv/data/;
        }}
        location /up/ {{
            proxy_ssl_verify on;
            proxy_ssl_trusted_certificate ca.pem;
            proxy_ssl_certificate client.pem;
            proxy_ssl_certificate_key client.key;
            proxy_pass https://api;
        }}
    }}
}}

stream {{
    upstream tcp_backend {{
        server 127.0.0.1:19000;
    }}
    server {{
        listen 5100;
        proxy_pass tcp_backend;
        proxy_timeout 30s;
        proxy_protocol on;
    }}
    server {{
        listen 5101 udp;
        proxy_pass 127.0.0.1:15101;
    }}
}}
"#,
        mime = directory
            .path()
            .join("mime.types")
            .display()
            .to_string()
            .replace('\\', "/"),
        cache = cache.display().to_string().replace('\\', "/"),
        htpasswd = directory
            .path()
            .join("htpasswd")
            .display()
            .to_string()
            .replace('\\', "/"),
    );
    // The `include mime.types` target must exist for the loader path.
    std::fs::write(
        directory.path().join("mime.types"),
        "types { text/html html; application/json json; }\n",
    )
    .unwrap();
    let parsed = parse_nginx_config(&text, Path::new("nginx.conf")).expect("parse");
    let mut budget = 256;
    let mut stack = vec![directory.path().join("nginx.conf")];
    let expanded =
        expand_includes(parsed, directory.path(), &mut budget, &mut stack).expect("expand");
    let config =
        materialize_nginx_app_default(&expanded, directory.path(), "full").expect("materialize");
    assert_eq!(config.virtual_hosts.len(), 1);
    assert_eq!(config.listeners.len(), 2, "80 + [::]:80");
    assert_eq!(config.upstreams.len(), 2, "api + tcp_backend");
    assert_eq!(config.streams.len(), 2);
    assert!(config.gzip.enabled);
    assert_eq!(config.limit_req_zones.len(), 1);
    assert!(config.proxy_cache.enabled);
    let api = config.upstreams.iter().find(|u| u.id == "api").unwrap();
    assert_eq!(
        api.load_balancing,
        UpstreamLoadBalancingStrategy::LeastConnections
    );
    let routes = &config.virtual_hosts[0].routes;
    assert_eq!(routes.len(), 6, "api, healthz, old, static, files, up");
    assert!(routes[0].limit_req.len() == 1 && routes[0].auth_basic.is_some());
    let upstream_tls = config.upstreams.iter().find(|u| u.id == "api").unwrap();
    assert!(
        upstream_tls.tls.is_some(),
        "proxy_ssl attaches to the shared upstream"
    );
}

#[test]
fn include_surface_expands_files_globs_and_nested_includes() {
    let root = tempfile::tempdir().expect("temp dir");
    let snippets = root.path().join("snippets");
    std::fs::create_dir_all(&snippets).unwrap();
    std::fs::write(snippets.join("frag.conf"), "return 200 \"frag\";\n").unwrap();
    std::fs::write(root.path().join("a.conf"), "server { listen 1; }\n").unwrap();
    std::fs::write(root.path().join("b.conf"), "server { listen 2; }\n").unwrap();
    std::fs::write(root.path().join("c.txt"), "ignore\n").unwrap();
    std::fs::write(
        root.path().join("nested.conf"),
        "include snippets/frag.conf;\n",
    )
    .unwrap();

    let pattern_glob = root
        .path()
        .join("*.conf")
        .display()
        .to_string()
        .replace('\\', "/");
    let pattern_nested = root
        .path()
        .join("nested.conf")
        .display()
        .to_string()
        .replace('\\', "/");
    let text = format!("include {pattern_glob};\ninclude {pattern_nested};\n");
    let parsed = parse_nginx_config(&text, Path::new("main.conf")).expect("parse");
    let mut budget = 64;
    let mut stack = Vec::new();
    let expanded = expand_includes(parsed, root.path(), &mut budget, &mut stack).expect("expand");
    // a.conf, b.conf, nested.conf → nested.conf expands to its fragment.
    let names = expanded.iter().map(|d| d.name.as_str()).collect::<Vec<_>>();
    // Glob matched a.conf, b.conf, nested.conf; nested.conf expands to the
    // fragment, and the second literal include of nested.conf expands again.
    assert_eq!(names, vec!["server", "server", "return", "return"]);
    assert_eq!(expanded[2].args, vec!["200", "frag"]);
}

#[test]
fn include_missing_and_cycle_fail_closed() {
    let root = tempfile::tempdir().expect("temp dir");
    let parsed =
        parse_nginx_config("include missing.conf;\n", Path::new("main.conf")).expect("parse");
    let mut budget = 16;
    let mut stack = Vec::new();
    let error = expand_includes(parsed, root.path(), &mut budget, &mut stack)
        .expect_err("missing include must fail");
    assert!(error.to_string().contains("matches no files"), "{error}");

    std::fs::write(root.path().join("loop.conf"), "include loop.conf;\n").unwrap();
    let parsed = parse_nginx_config(
        &format!("include {};\n", nginx_path(&root.path().join("loop.conf"))),
        Path::new("main.conf"),
    )
    .expect("parse");
    let mut budget = 16;
    let mut stack = Vec::new();
    let error = expand_includes(parsed, root.path(), &mut budget, &mut stack)
        .expect_err("include cycle must fail");
    assert!(error.to_string().contains("cycle"), "{error}");
}

#[test]
fn load_nginx_compat_round_trips_files_and_directories() {
    let root = tempfile::tempdir().expect("temp dir");
    let sites = root.path().join("sites-enabled");
    let stream_dir = root.path().join("stream-conf.d");
    std::fs::create_dir_all(&sites).unwrap();
    std::fs::create_dir_all(&stream_dir).unwrap();
    std::fs::write(
        sites.join("web.conf"),
        r#"
server {
    listen 80;
    server_name web.example.com;
    location / { proxy_pass http://127.0.0.1:18080; }
}
"#,
    )
    .unwrap();
    std::fs::write(
        stream_dir.join("im.stream.conf"),
        r#"
server {
    listen 5100;
    proxy_pass 127.0.0.1:15100;
}
"#,
    )
    .unwrap();

    let report = load_nginx_compat(&sites, "compat").expect("load directory");
    assert_eq!(report.app.virtual_hosts.len(), 1);
    assert_eq!(report.app.streams.len(), 1);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);

    let file_report = load_nginx_compat(&sites.join("web.conf"), "compat-file").expect("load file");
    assert_eq!(file_report.app.virtual_hosts.len(), 1);

    let missing = load_nginx_compat(&root.path().join("absent"), "compat")
        .map(|_| ())
        .expect_err("missing path must fail");
    assert!(missing.to_string().contains("does not exist"), "{missing}");
}

#[test]
fn load_nginx_compat_loads_a_full_nginx_conf_file_with_includes() {
    let root = tempfile::tempdir().expect("temp dir");
    std::fs::write(
        root.path().join("mime.types"),
        "types { text/html html; application/json json; }
",
    )
    .unwrap();
    let sites = root.path().join("sites-enabled");
    std::fs::create_dir_all(&sites).unwrap();
    std::fs::write(
        sites.join("site.conf"),
        "server {
    listen 8081;
    server_name full.example.com;
    location / { return 200 \"ok\"; }
}
",
    )
    .unwrap();
    std::fs::write(
        root.path().join("nginx.conf"),
        format!(
            "user nginx;
worker_processes auto;
events {{ worker_connections 1024; }}
http {{
    include {};
    server {{
        listen 8080;
        server_name main.example.com;
        location / {{ return 200 \"main\"; }}
    }}
}}
stream {{
    server {{
        listen 5200;
        proxy_pass 127.0.0.1:15200;
    }}
}}
",
            root.path()
                .join("mime.types")
                .display()
                .to_string()
                .replace('\\', "/")
        ),
    )
    .unwrap();
    let report = load_nginx_compat(&root.path().join("nginx.conf"), "full-file").expect("load");
    assert_eq!(
        report.app.virtual_hosts.len(),
        1,
        "the full conf has one server"
    );
    assert_eq!(report.app.listeners.len(), 1);
    assert_eq!(report.app.listeners[0].port, 8080);
    assert_eq!(report.app.streams.len(), 1);
    assert_eq!(report.app.streams[0].port, 5200);
}

#[test]
fn merge_nginx_apps_keeps_both_files_vhosts_listeners_and_streams() {
    let left = materialize_ok(
        r#"
server {
    listen 443 ssl;
    server_name left.example.com;
    ssl_certificate /etc/ssl/left.pem;
    ssl_certificate_key /etc/ssl/left.key;
    location / { return 200 "left"; }
}
stream {
    server { listen 5100; proxy_pass 127.0.0.1:15100; }
}
"#,
    );
    let right = materialize_ok(
        r#"
server {
    listen 443 ssl;
    server_name right.example.com;
    ssl_certificate /etc/ssl/right.pem;
    ssl_certificate_key /etc/ssl/right.key;
    location / { return 200 "right"; }
}
"#,
    );
    let merged = merge_nginx_apps(left, right).expect("merge");
    assert_eq!(merged.virtual_hosts.len(), 2);
    assert_eq!(merged.listeners.iter().filter(|l| l.port == 443).count(), 1);
    assert_eq!(merged.streams.len(), 1);
    let policy = merged
        .tls_policies
        .iter()
        .find(|p| {
            p.id == merged
                .listeners
                .iter()
                .find(|l| l.port == 443)
                .unwrap()
                .tls_policy_ref
                .as_deref()
                .unwrap()
        })
        .unwrap();
    assert!(policy.certificate_refs().count() >= 2);
    // Resource ids from the second file are rewritten to avoid collisions.
    let ids = merged
        .resources
        .iter()
        .map(|r| r.id().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn load_report_skips_unmaterializable_site_files_with_diagnostics() {
    let root = tempfile::tempdir().expect("temp dir");
    let sites = root.path().join("sites-enabled");
    std::fs::create_dir_all(&sites).unwrap();
    std::fs::write(
        sites.join("ok.conf"),
        "server { listen 80; server_name ok.example.com; location / { return 200 \"ok\"; } }\n",
    )
    .unwrap();
    std::fs::write(
        sites.join("bad.conf"),
        "server { listen 80; server_name bad.example.com; location @named { root /srv; } }\n",
    )
    .unwrap();
    let report = load_nginx_compat(&sites, "compat").expect("load");
    assert_eq!(report.app.virtual_hosts.len(), 1);
    assert_eq!(report.skipped.len(), 1);
    assert!(
        report.skipped[0].1.contains("at least one location"),
        "{:?}",
        report.skipped
    );
}

#[test]
fn accepted_but_unenforced_nginx_directives_surface_a_diagnostic() {
    let directory = TempDir::new().expect("temp dir");
    let config = directory.path().join("gzip.conf");
    std::fs::write(
        &config,
        r#"
server {
    listen 8080;
    server_name gzip.example.com;
    gzip_comp_level 6;
    location / { return 200 "ok"; }
}
"#,
    )
    .expect("write config");

    let report = load_nginx_compat(&config, "diagnostics").expect("load config");
    assert!(
        report.ignored.iter().any(|diagnostic| {
            diagnostic.message.contains("gzip_comp_level")
                && diagnostic.message.contains("not enforced")
        }),
        "an accepted-but-unenforced directive must warn instead of silently doing nothing: {:?}",
        report.ignored
    );
}

// ---- Wave 6: gRPC-over-HTTP/2 upstream (`ngx_http_grpc_module`) ----

#[test]
fn grpc_pass_materializes_plaintext_resource_and_retry_policy() {
    let config = materialize_ok(
        r#"
upstream grpc_pool {
    server 127.0.0.1:9101;
    server 127.0.0.1:9102;
}
server {
    listen 80;
    server_name grpc.example.com;
    location /grpc.test.Echo/ {
        grpc_pass grpc://127.0.0.1:9100;
        grpc_set_header X-Sent $host;
        grpc_connect_timeout 1s;
        grpc_send_timeout 2s;
        grpc_read_timeout 3s;
        grpc_buffer_size 8k;
    }
    location /retry/ {
        grpc_pass grpc_pool;
        grpc_next_upstream error timeout;
        grpc_next_upstream_tries 2;
        grpc_next_upstream_timeout 5s;
        grpc_intercept_errors on;
    }
}
"#,
    );
    let grpc = config
        .resources
        .iter()
        .find(|resource| matches!(resource, ResourceConfig::Grpc { .. }))
        .expect("gRPC resource");
    match grpc {
        ResourceConfig::Grpc {
            upstream_ref,
            request_set_headers,
            connect_timeout_ms,
            send_timeout_ms,
            read_timeout_ms,
            buffer_size,
            ..
        } => {
            assert!(upstream_ref.starts_with("literal-127-0-0-1-9100"));
            assert_eq!(request_set_headers, &vec!["X-Sent $host".to_owned()]);
            assert_eq!(*connect_timeout_ms, 1000);
            assert_eq!(*send_timeout_ms, 2000);
            assert_eq!(*read_timeout_ms, 3000);
            assert_eq!(*buffer_size, 8192);
        }
        other => panic!("expected gRPC resource, got {other:?}"),
    }
    // The literal target became an upstream with the http scheme (h2c).
    assert!(config.upstreams.iter().any(|upstream| upstream
        .targets
        .iter()
        .any(|target| target.url == "http://127.0.0.1:9100")));
    // The declared upstream name resolves to the pool; retry policy is bounded
    // by the pool size and carries the declared conditions.
    let retry = config
        .resources
        .iter()
        .filter_map(|resource| match resource {
            ResourceConfig::Grpc {
                upstream_ref,
                retry,
                ..
            } if upstream_ref == "grpc_pool" => retry.as_ref(),
            _ => None,
        })
        .next()
        .expect("retry policy");
    assert_eq!(retry.max_attempts, 2);
    assert_eq!(retry.timeout_ms, 5000);
}

#[test]
fn grpc_settings_inherit_from_http_and_location_overrides() {
    let config = materialize_ok(
        r#"
grpc_set_header X-Level http;
grpc_connect_timeout 9s;
grpc_hide_header X-Hidden;
server {
    listen 80;
    server_name grpc.example.com;
    grpc_set_header X-Level server;
    location /a/ {
        grpc_pass grpc://127.0.0.1:9100;
        grpc_read_timeout 4s;
    }
    location /b/ {
        grpc_pass grpc://127.0.0.1:9100;
        grpc_set_header X-Level location;
        grpc_hide_header X-Hidden-2;
    }
}
"#,
    );
    let mut headers = Vec::new();
    for resource in &config.resources {
        if let ResourceConfig::Grpc {
            request_set_headers,
            connect_timeout_ms,
            read_timeout_ms,
            intercept_errors,
            ..
        } = resource
        {
            headers.push(request_set_headers.clone());
            // nginx http-level connect timeout is inherited.
            assert_eq!(*connect_timeout_ms, 9000);
            assert!(!intercept_errors);
            let _ = read_timeout_ms;
        }
    }
    assert_eq!(headers.len(), 2);
    // A location that declares no grpc_set_header inherits the http list
    // (server-level declarations replace it, then location-level replaces that).
    assert_eq!(
        headers[0],
        vec!["X-Level server".to_owned()],
        "location /a/ inherits the server-level set-header list"
    );
    assert_eq!(
        headers[1],
        vec!["X-Level location".to_owned()],
        "location /b/ replaces the inherited list"
    );
    let hide_lists: Vec<&Vec<String>> = config
        .resources
        .iter()
        .filter_map(|resource| match resource {
            ResourceConfig::Grpc {
                response_policy, ..
            } => response_policy.as_ref().map(|policy| &policy.hide_headers),
            _ => None,
        })
        .collect();
    assert_eq!(hide_lists.len(), 2);
    assert!(
        hide_lists
            .iter()
            .any(|list| list.contains(&"x-hidden".to_owned())
                || list.contains(&"X-Hidden".to_owned()))
    );
}

#[test]
fn grpc_ssl_materializes_tls_policy_with_sni_override() {
    let directory = TempDir::new().expect("temp dir");
    std::fs::write(directory.path().join("ca.pem"), "ca").expect("write ca");
    std::fs::write(directory.path().join("client.pem"), "cert").expect("write cert");
    std::fs::write(directory.path().join("client.key"), "key").expect("write key");
    let text = r#"
server {
    listen 80;
    server_name grpc.example.com;
    location /a/ {
        grpc_ssl_verify on;
        grpc_ssl_verify_depth 2;
        grpc_ssl_trusted_certificate ca.pem;
        grpc_ssl_certificate client.pem;
        grpc_ssl_certificate_key client.key;
        grpc_ssl_server_name on;
        grpc_ssl_name localhost;
        grpc_ssl_protocols TLSv1.3;
        grpc_pass grpcs://127.0.0.1:9101;
    }
    location /b/ {
        grpc_ssl_verify on;
        grpc_ssl_trusted_certificate ca.pem;
        grpc_ssl_server_name on;
        grpc_ssl_name localhost;
        grpc_pass grpcs://127.0.0.1:9101;
        grpc_set_header X-Other location;
    }
}
"#;
    let parsed = parse_nginx_config(text, Path::new("site.conf")).expect("parse");
    let config =
        materialize_nginx_app_default(&parsed, directory.path(), "surface").expect("materialize");
    let tls_policies: Vec<_> = config
        .upstreams
        .iter()
        .filter_map(|upstream| upstream.tls.as_ref())
        .collect();
    // Two locations with different `grpc_ssl_*` policies point at the same
    // authority; nginx scopes the policy per location, so the materializer
    // creates one policy-scoped upstream per distinct policy.
    assert_eq!(tls_policies.len(), 2);
    for tls in &tls_policies {
        assert_eq!(
            tls.trust_mode,
            sdkwork_webserver_core::UpstreamTlsTrustMode::Custom
        );
        assert_eq!(tls.ca_certificate_files.len(), 1);
        assert!(tls.ca_certificate_files[0].ends_with("ca.pem"));
        assert_eq!(tls.server_name.as_deref(), Some("localhost"));
    }
    assert!(tls_policies.iter().any(|tls| {
        tls.client_certificate_file.is_some()
            && tls.minimum_version == sdkwork_webserver_core::TlsVersion::Tls13
            && tls.maximum_version == sdkwork_webserver_core::TlsVersion::Tls13
    }));
}

#[test]
fn grpc_unsupported_forms_fail_closed_with_located_diagnostics() {
    for (body, expected) in [
        (
            "grpc_pass grpc://127.0.0.1:9100/v1;",
            "URI part",
        ),
        ("grpc_pass $backend;", "variable `grpc_pass` targets"),
        (
            "grpc_pass unix:/tmp/grpc.sock;",
            "unix:",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_buffering on;",
            "grpc_buffering",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_ssl_conf_command Options;",
            "grpc_ssl_conf_command",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_socket_keepalive maybe;",
            "grpc_socket_keepalive",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_bind unix:/tmp/source.sock;",
            "grpc_bind",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_verify off;",
            "grpc_ssl_verify off",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_server_name off;",
            "grpc_ssl_server_name off",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_trusted_certificate ca.pem;",
            "requires `grpc_ssl_verify on`",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_verify on; grpc_ssl_certificate client.pem;",
            "requires `grpc_ssl_certificate_key`",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_ciphers HIGH;",
            "grpc_ssl_ciphers",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_session_reuse on;",
            "grpc_ssl_session_reuse",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_buffers 8 8k;",
            "grpc_buffers",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_busy_buffers_size 8k;",
            "grpc_busy_buffers_size",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_internal_trailers on;",
            "grpc_internal_trailers",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_limit_rate 10k;",
            "grpc_limit_rate",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_max_temp_file_size 8m;",
            "grpc_max_temp_file_size",
        ),
        (
            "grpc_pass grpc://127.0.0.1:9100; grpc_temp_path /tmp;",
            "grpc_temp_path",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_crl revoked.pem;",
            "grpc_ssl_crl",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_conf_command Options -session_tickets;",
            "grpc_ssl_conf_command",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_password_file pass.txt;",
            "grpc_ssl_password_file",
        ),
        (
            "grpc_pass grpcs://127.0.0.1:9100; grpc_ssl_certificate_cache max=8;",
            "grpc_ssl_certificate_cache",
        ),
    ] {
        let text = format!(
            "server {{ listen 80; server_name grpc.example.com; location / {{ {body} }} }}"
        );
        materialize_err(&text, expected);
    }
    // `grpc_pass` is a location handler in nginx; http/server contexts fail
    // closed with a located diagnostic instead of being silently ignored.
    materialize_err(
        "server { listen 80; server_name grpc.example.com; grpc_pass grpc://127.0.0.1:9100; }",
        "only allowed inside a `location` block",
    );
}

/// The nginx `mail {}` context executes the Wave 9A listener plane: listeners,
/// protocol, server_name, timeout/so_keepalive/proxy_protocol, bounded client
/// buffers, the bounded auth-mechanism vocabulary, and smtp greeting delay.
#[test]
fn mail_listeners_materialize_with_nginx_defaults_and_protocol_knobs() {
    let config = materialize_ok(
        r#"
mail {
    server {
        listen 127.0.0.1:2525 proxy_protocol;
        protocol pop3;
        server_name pop.example.com;
        timeout 30s;
        so_keepalive on;
        pop3_auth plain;
    }
    server {
        listen 127.0.0.1:2993;
        protocol smtp;
        server_name smtp.example.com;
        smtp_client_buffer 8k;
        smtp_greeting_delay 500ms;
        smtp_auth plain login;
    }
}
"#,
    );
    assert_eq!(config.mail.servers.len(), 2);
    let pop3 = &config.mail.servers[0];
    assert_eq!(pop3.protocol, MailServerProtocol::Pop3);
    assert_eq!(pop3.bind, "127.0.0.1");
    assert_eq!(pop3.port, 2525);
    assert_eq!(pop3.server_name.as_deref(), Some("pop.example.com"));
    assert_eq!(pop3.timeout_ms, 30_000);
    assert!(pop3.so_keepalive);
    assert!(pop3.proxy_protocol);
    // nginx advertises AUTH LOGIN implicitly for POP3 whenever PLAIN is
    // enabled; `login` is not a configurable pop3_auth token.
    assert_eq!(
        pop3.pop3_auth,
        vec![MailAuthMechanism::Plain, MailAuthMechanism::Login]
    );
    assert_eq!(pop3.client_buffer_bytes(), 4 * 1024);

    let smtp = &config.mail.servers[1];
    assert_eq!(smtp.protocol, MailServerProtocol::Smtp);
    assert_eq!(smtp.port, 2993);
    assert_eq!(smtp.timeout_ms, 60_000, "nginx mail timeout default");
    assert!(!smtp.so_keepalive);
    assert!(!smtp.proxy_protocol);
    assert_eq!(smtp.smtp_client_buffer, 8 * 1024);
    assert_eq!(smtp.smtp_greeting_delay_ms, 500);
    assert_eq!(
        smtp.smtp_auth,
        vec![MailAuthMechanism::Plain, MailAuthMechanism::Login]
    );
}

/// Wave 9B mail features materialize: `auth_http*`, frontend TLS/STARTTLS,
/// the backend relay policy (`proxy_*`, `xclient`) and `max_errors` are
/// inherited from the mail context into each server.
#[test]
fn mail_9b_features_materialize_with_context_inheritance() {
    let config = materialize_ok(
        r#"
mail {
    auth_http 127.0.0.1:9000/auth;
    auth_http_timeout 3s;
    auth_http_header X-Tenant acme;
    ssl_certificate cert.pem;
    ssl_certificate_key key.pem;
    ssl_protocols TLSv1.2 TLSv1.3;
    xclient off;
    proxy_buffer 8k;
    proxy_timeout 30s;
    max_errors 7;

    server {
        listen 127.0.0.1:2993 ssl;
        protocol smtp;
        starttls off;
    }

    server {
        listen 127.0.0.1:2994;
        protocol pop3;
        starttls on;
        proxy_protocol on;
        proxy_smtp_auth on;
        proxy_pass_error_message on;
        max_errors 3;
    }
}
"#,
    );
    assert_eq!(config.mail.servers.len(), 2);
    let smtp = &config.mail.servers[0];
    let auth = smtp.auth_http.as_ref().expect("inherited auth_http");
    assert_eq!(auth.uri, "127.0.0.1:9000/auth");
    assert_eq!(auth.timeout_ms, 3_000);
    assert_eq!(auth.headers, vec!["X-Tenant: acme".to_owned()]);
    let tls = smtp.tls.as_ref().expect("inherited mail TLS");
    assert!(tls.implicit, "listen … ssl selects implicit TLS");
    assert_eq!(tls.protocols.len(), 2);
    assert!(smtp.proxy.enabled);
    assert!(
        !smtp.proxy.xclient,
        "xclient off inherited from mail context"
    );
    assert_eq!(smtp.max_errors, 7);

    let pop3 = &config.mail.servers[1];
    let tls = pop3.tls.as_ref().expect("inherited mail TLS");
    assert!(!tls.implicit);
    assert_eq!(
        tls.starttls,
        MailStarttlsMode::On,
        "server starttls overrides the inherited default"
    );
    assert!(pop3.proxy.proxy_protocol, "backend PROXY protocol");
    assert!(pop3.proxy.smtp_auth);
    assert!(pop3.proxy.pass_error_message);
    assert_eq!(pop3.max_errors, 3);
    assert!(!pop3.proxy.xclient, "xclient off is inherited");
}

/// Wave 14B mail client-certificate verification materializes with nginx
/// mail-context inheritance: `ssl_verify_client`, `ssl_verify_depth`,
/// `ssl_client_certificate`, `ssl_trusted_certificate` and
/// `auth_http_pass_client_cert` reach the typed mail TLS policy, and a
/// server-level verify mode overrides the inherited one.
#[test]
fn mail_14b_client_certificate_policy_materializes_with_inheritance() {
    let config = materialize_ok(
        r#"
mail {
    auth_http 127.0.0.1:9000/auth;
    auth_http_pass_client_cert on;
    ssl_certificate cert.pem;
    ssl_certificate_key key.pem;
    ssl_verify_client optional_no_ca;
    ssl_verify_depth 2;
    ssl_client_certificate ca.pem;

    server {
        listen 127.0.0.1:2993 ssl;
        protocol smtp;
        ssl_trusted_certificate chain.pem;
    }

    server {
        listen 127.0.0.1:2994 ssl;
        protocol imap;
        ssl_verify_client on;
        ssl_trusted_certificate chain.pem;
        ssl_client_certificate client-ca.pem;
        ssl_verify_depth 0;
    }
}
"#,
    );
    assert_eq!(config.mail.servers.len(), 2);
    let smtp = &config.mail.servers[0];
    let auth = smtp.auth_http.as_ref().expect("auth_http");
    assert!(auth.pass_client_cert);
    let tls = smtp.tls.as_ref().expect("mail TLS");
    assert_eq!(tls.verify_client, MailClientVerifyMode::OptionalNoCa);
    assert_eq!(tls.verify_depth, 2);
    assert!(tls
        .client_certificate_file
        .as_deref()
        .is_some_and(|path| path.ends_with("ca.pem")));
    assert!(tls
        .trusted_certificate_file
        .as_deref()
        .is_some_and(|path| path.ends_with("chain.pem")));

    let imap = &config.mail.servers[1];
    let tls = imap.tls.as_ref().expect("mail TLS");
    assert_eq!(tls.verify_client, MailClientVerifyMode::On);
    assert_eq!(tls.verify_depth, 0);
    assert!(tls
        .client_certificate_file
        .as_deref()
        .is_some_and(|path| path.ends_with("client-ca.pem")));
}

/// Forms the rustls TLS stack and the bounded runtime cannot honour fail
/// closed with a located diagnostic instead of being accepted and ignored.
#[test]
fn mail_9b_unsupported_forms_fail_closed_with_located_diagnostics() {
    for (nginx, expected) in [
        (
            "mail { auth_http 127.0.0.1:9000/auth; server { listen 127.0.0.1:2993; protocol smtp; ssl_ciphers HIGH:!aNULL; } }",
            "ssl_ciphers",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; ssl_conf_command Options PrioritizeChaCha; } }",
            "ssl_conf_command",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; ssl_crl crl.pem; } }",
            "ssl_crl",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; ssl_password_file pass.txt; } }",
            "ssl_password_file",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; ssl_session_cache shared:SSL:10m; } }",
            "ssl_session_cache",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; resolver not-an-ip; } }",
            "IP literal",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; resolver_timeout soon; } }",
            "resolver_timeout",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; set_real_ip_from not-a-network; } }",
            "IP address or CIDR",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; smtp_capabilities \"\"; } }",
            "capability",
        ),
        (
            "mail { server { listen 127.0.0.1:2993 ssl; protocol imap; } }",
            "requires `ssl_certificate`",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol imap; starttls on; } }",
            "requires `ssl_certificate`",
        ),
        (
            "mail { auth_http not a url; server { listen 127.0.0.1:2993; protocol imap; } }",
            "auth_http",
        ),
        (
            "mail { ssl_certificate cert.pem; ssl_certificate_key key.pem; ssl_verify_client on; server { listen 127.0.0.1:2993 ssl; protocol imap; } }",
            "requires `ssl_client_certificate`",
        ),
        (
            "mail { ssl_certificate cert.pem; ssl_certificate_key key.pem; ssl_client_certificate ca.pem; server { listen 127.0.0.1:2993 ssl; protocol imap; } }",
            "require `ssl_verify_client",
        ),
        (
            "mail { ssl_certificate cert.pem; ssl_certificate_key key.pem; ssl_verify_depth -1; server { listen 127.0.0.1:2993 ssl; protocol imap; } }",
            "non-negative integer",
        ),
        (
            "mail { ssl_certificate cert.pem; ssl_certificate_key key.pem; ssl_verify_client maybe; server { listen 127.0.0.1:2993 ssl; protocol imap; } }",
            "on|off|optional|optional_no_ca",
        ),
        (
            "mail { max_errors 0; server { listen 127.0.0.1:2993; protocol imap; } }",
            "max_errors",
        ),
        (
            "mail { proxy_buffer 1; server { listen 127.0.0.1:2993; protocol imap; } }",
            "proxy_buffer",
        ),
        (
            "mail { server { listen 127.0.0.1:2993; protocol smtp; ssl_protocols TLSv1.1; } }",
            "ssl_protocols",
        ),
    ] {
        materialize_err(nginx, expected);
    }
}

// ---- Wave 7D: CGI-family buffering / store / rate / ranges / ignore headers ----

#[test]
fn fastcgi_wave_7d_buffering_store_rate_and_ranges_materialize() {
    let config = materialize_ok(
        r#"
events {}
http {
  fastcgi_param SCRIPT_NAME $fastcgi_script_name;
  server {
    listen 8080;
    server_name example.com;
    location /fcgi {
      fastcgi_pass 127.0.0.1:9100;
      fastcgi_buffer_size 8k;
      fastcgi_buffers 16 8k;
      fastcgi_busy_buffers_size 32k;
      fastcgi_store /tmp/sdkwork-store$uri;
      fastcgi_store_access user:rw group:rw all:r;
      fastcgi_limit_rate 10k;
      fastcgi_force_ranges on;
      fastcgi_ignore_headers X-Accel-Redirect Cache-Control;
      fastcgi_pass_request_body off;
    }
  }
}
"#,
    );
    let resource = config
        .resources
        .iter()
        .find(|resource| matches!(resource, ResourceConfig::FastCgi { .. }))
        .expect("FastCGI resource");
    match resource {
        ResourceConfig::FastCgi {
            buffer_policy,
            store,
            limit_rate_bytes_per_second,
            force_ranges,
            ignore_headers,
            pass_request_body,
            ..
        } => {
            let policy = buffer_policy.expect("buffer policy");
            assert_eq!(policy.header_bytes, 8 * 1024);
            assert_eq!(policy.chunks, 16);
            assert_eq!(policy.chunk_bytes, 8 * 1024);
            assert_eq!(policy.busy_bytes, 32 * 1024);
            let store = store.as_ref().expect("store policy");
            assert_eq!(store.path, "/tmp/sdkwork-store$uri");
            assert_eq!(store.access_mode, 0o664);
            assert_eq!(*limit_rate_bytes_per_second, Some(10 * 1024));
            assert!(*force_ranges);
            assert!(!*pass_request_body);
            assert_eq!(
                ignore_headers,
                &vec!["X-Accel-Redirect".to_owned(), "Cache-Control".to_owned()]
            );
        }
        _ => unreachable!(),
    }
}

#[test]
fn uwsgi_scgi_wave_7d_forms_materialize_per_prefix() {
    let config = materialize_ok(
        r#"
events {}
http {
  server {
    listen 8080;
    server_name example.com;
    location /u {
      uwsgi_pass 127.0.0.1:9101;
      uwsgi_buffer_size 4k;
      uwsgi_buffers 8 4k;
      uwsgi_busy_buffers_size 8k;
      uwsgi_store /tmp/sdkwork-uwsgi$uri;
      uwsgi_store_access user:rw;
      uwsgi_limit_rate 4k;
      uwsgi_force_ranges on;
      uwsgi_ignore_headers Expires;
      uwsgi_pass_request_body off;
    }
    location /s {
      scgi_pass 127.0.0.1:9102;
      scgi_buffer_size 4k;
      scgi_buffers 8 4k;
      scgi_busy_buffers_size 8k;
      scgi_store /tmp/sdkwork-scgi$uri;
      scgi_store_access user:rw group:r;
      scgi_limit_rate 2k;
      scgi_force_ranges on;
      scgi_ignore_headers Vary;
      scgi_pass_request_body off;
    }
  }
}
"#,
    );
    let cgi_resources: Vec<_> = config
        .resources
        .iter()
        .filter_map(|resource| match resource {
            ResourceConfig::CgiUpstream { protocol, .. } => Some((*protocol, resource)),
            _ => None,
        })
        .collect();
    assert_eq!(cgi_resources.len(), 2);
    for (protocol, resource) in cgi_resources {
        match resource {
            ResourceConfig::CgiUpstream {
                buffer_policy,
                store,
                limit_rate_bytes_per_second,
                force_ranges,
                ignore_headers,
                pass_request_body,
                ..
            } => {
                assert!(buffer_policy.is_some(), "{protocol:?} buffer policy");
                assert!(store.is_some(), "{protocol:?} store policy");
                assert!(limit_rate_bytes_per_second.is_some());
                assert!(*force_ranges);
                assert_eq!(ignore_headers.len(), 1);
                assert!(!*pass_request_body);
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn memcached_and_grpc_wave_7d_forms_materialize() {
    let config = materialize_ok(
        r#"
events {}
http {
  server {
    listen 8080;
    server_name example.com;
    location /m {
      set $memcached_key $uri;
      memcached_pass 127.0.0.1:9103;
      memcached_buffer_size 8k;
      memcached_gzip_flag 2;
    }
    location /g {
      grpc_pass grpc://127.0.0.1:9104;
      grpc_ignore_headers X-Accel-Expires Expires;
    }
  }
}
"#,
    );
    let memcached = config
        .resources
        .iter()
        .find(|resource| matches!(resource, ResourceConfig::Memcached { .. }))
        .expect("memcached resource");
    match memcached {
        ResourceConfig::Memcached {
            buffer_bytes,
            gzip_flag,
            ..
        } => {
            assert_eq!(*buffer_bytes, Some(8 * 1024));
            assert_eq!(*gzip_flag, Some(2));
        }
        _ => unreachable!(),
    }
    let grpc = config
        .resources
        .iter()
        .find(|resource| matches!(resource, ResourceConfig::Grpc { .. }))
        .expect("gRPC resource");
    match grpc {
        ResourceConfig::Grpc { ignore_headers, .. } => {
            assert_eq!(ignore_headers.len(), 2);
        }
        _ => unreachable!(),
    }
}

#[test]
fn cgi_wave_14a_temp_spool_and_connection_control_materialize() {
    // Wave 14A: the temp-spool family and the connection-control residuals are
    // executed instead of fail-closed. The FastCGI resource carries the
    // resolved nginx policy (defaults included).
    let config = materialize_ok(
        r#"
events {}
http {
    fastcgi_param SCRIPT_NAME $fastcgi_script_name;
    server {
        listen 8080;
        server_name example.com;
        location /x {
            fastcgi_pass 127.0.0.1:9100;
            fastcgi_max_temp_file_size 1m;
            fastcgi_temp_path /var/cache/nginx/fastcgi;
            fastcgi_temp_file_write_size 16k;
            fastcgi_ignore_client_abort on;
            fastcgi_catch_stderr "PHP Fatal error:  ";
            fastcgi_catch_stderr "panic:";
            fastcgi_send_lowat 12000;
        }
    }
}
"#,
    );
    let resource = config
        .resources
        .iter()
        .find(|resource| matches!(resource, ResourceConfig::FastCgi { .. }))
        .expect("fastcgi resource");
    match resource {
        ResourceConfig::FastCgi {
            temp_policy,
            ignore_client_abort,
            catch_stderr,
            ..
        } => {
            let policy = temp_policy.as_ref().expect("temp policy");
            assert_eq!(policy.max_file_bytes, 1024 * 1024);
            assert_eq!(policy.write_chunk_bytes, 16 * 1024);
            assert_eq!(
                policy.path.as_deref(),
                Some("/var/cache/nginx/fastcgi"),
                "the single-path form is executed"
            );
            assert!(*ignore_client_abort);
            assert_eq!(
                catch_stderr,
                &vec!["PHP Fatal error:  ".to_owned(), "panic:".to_owned()]
            );
        }
        _ => unreachable!(),
    }

    // nginx's temp-spool defaults are materialized even when undeclared.
    let default_config = materialize_ok(
        r#"
events {}
http {
    server {
        listen 8080;
        server_name example.com;
        location /x { fastcgi_pass 127.0.0.1:9100; }
    }
}
"#,
    );
    let resource = default_config
        .resources
        .iter()
        .find(|resource| matches!(resource, ResourceConfig::FastCgi { .. }))
        .expect("fastcgi resource");
    let ResourceConfig::FastCgi { temp_policy, .. } = resource else {
        unreachable!()
    };
    let policy = temp_policy.as_ref().expect("default temp policy");
    assert_eq!(policy.max_file_bytes, 1024 * 1024 * 1024, "nginx default");
    assert_eq!(policy.write_chunk_bytes, 8 * 1024, "nginx default 2 * size");

    // uWSGI / SCGI share the executed families.
    let cgi_config = materialize_ok(
        r#"
events {}
http {
    server {
        listen 8080;
        server_name example.com;
        location /u { uwsgi_pass 127.0.0.1:9101; uwsgi_max_temp_file_size 0; uwsgi_ignore_client_abort on; uwsgi_temp_path /spool/uwsgi; }
        location /s { scgi_pass 127.0.0.1:9102; scgi_temp_file_write_size 8k; }
    }
}
"#,
    );
    let uwsgi = cgi_config
        .resources
        .iter()
        .find(|resource| {
            matches!(
                resource,
                ResourceConfig::CgiUpstream {
                    protocol: sdkwork_webserver_core::config::CgiUpstreamProtocol::Uwsgi,
                    ..
                }
            )
        })
        .expect("uwsgi resource");
    match uwsgi {
        ResourceConfig::CgiUpstream {
            temp_policy,
            ignore_client_abort,
            ..
        } => {
            let policy = temp_policy.as_ref().expect("uwsgi temp policy");
            assert_eq!(policy.max_file_bytes, 0, "0 disables the spool tier");
            assert_eq!(policy.path.as_deref(), Some("/spool/uwsgi"));
            assert!(*ignore_client_abort);
        }
        _ => unreachable!(),
    }

    // `fastcgi_send_lowat` is accepted-unenforced with nginx-on-Linux semantics
    // and an explicit diagnostic (nginx logs "not supported, ignored" too).
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("site.conf");
    std::fs::write(
        &path,
        "events {} http { server { listen 8080; server_name x; location /x { fastcgi_pass 127.0.0.1:9100; fastcgi_send_lowat 12000; } } }",
    )
    .expect("write");
    let report = load_nginx_compat(&path, "surface").expect("load");
    assert!(
        report.ignored.iter().any(
            |diagnostic| diagnostic.message.contains("fastcgi_send_lowat")
                && diagnostic.message.contains("SO_SNDLOWAT")
        ),
        "fastcgi_send_lowat must be reported as accepted-unenforced with the Linux reason: {:?}",
        report.ignored
    );
}

#[test]
fn cgi_wave_14a_unsupported_temp_and_abort_forms_fail_closed_precisely() {
    for (body, expected) in [
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_temp_path /tmp/fcgi 1 2;",
            "single-path form",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_temp_path /tmp/$host;",
            "cannot contain variables",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_temp_path relative/spool;",
            "absolute path",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_temp_path /var/../etc;",
            "absolute path",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_buffer_size 8k; fastcgi_max_temp_file_size 4k;",
            "at least the largest response buffer",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_buffer_size 8k; fastcgi_temp_file_write_size 4k;",
            "at least the largest response buffer",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_catch_stderr one two;",
            "takes exactly one string",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_send_lowat;",
            "requires a size",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_send_lowat bogus;",
            "invalid `fastcgi_send_lowat` size",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_store store$uri;",
            "must be absolute",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_store on;",
            "fastcgi_store on",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_limit_rate $limit_rate;",
            "variable rate",
        ),
        (
            "fastcgi_pass 127.0.0.1:9100; fastcgi_store /tmp/store$unknown;",
            "not executable",
        ),
        (
            "uwsgi_pass 127.0.0.1:9101; uwsgi_busy_buffers_size 256;",
            "outside the executable",
        ),
        (
            "memcached_pass 127.0.0.1:9103; memcached_gzip_flag 0;",
            "can never match",
        ),
        (
            "memcached_pass 127.0.0.1:9103; memcached_buffer_size 100;",
            "outside the executable",
        ),
    ] {
        let prefix = if body.starts_with("memcached_pass") {
            "set $memcached_key $uri; "
        } else {
            ""
        };
        materialize_err(
            &format!(
                "events {{}} http {{ fastcgi_param SCRIPT_NAME $fastcgi_script_name; server {{ listen 8080; server_name example.com; location /x {{ {prefix}{body} }} }} }}"
            ),
            expected,
        );
    }
}
