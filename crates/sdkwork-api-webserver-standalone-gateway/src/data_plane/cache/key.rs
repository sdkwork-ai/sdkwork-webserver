//! Canonical cache keys and the Vary input fingerprint.

use std::collections::BTreeMap;

/// A request fingerprint that identifies one cacheable representation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey {
    pub method: String,
    pub host: String,
    pub path: String,
    pub query: String,
    /// nginx `slice` identity: the `Range` value of the slice this entry holds
    /// (`bytes=<start>-<end>`). Empty for whole-object entries. nginx encodes
    /// the same component through the operator's
    /// `proxy_cache_key "$uri|$slice_range"`; the runtime has no key template,
    /// so it records the identity structurally — a hit can only ever answer
    /// the exact slice range it was stored for.
    pub variant: String,
    /// Fully expanded nginx `proxy_cache_key`. When present it replaces the
    /// structural method/host/path/query identity; `variant` and Vary remain
    /// additional representation dimensions.
    pub custom_identity: String,
    /// Vary input: normalized request header values the cached response
    /// varies on (lowercase names, sorted).
    pub vary_input: BTreeMap<String, String>,
}

impl CacheKey {
    pub fn new(
        method: &str,
        host: &str,
        path: &str,
        query: Option<&str>,
        vary_names: &[String],
        request_headers: &axum::http::HeaderMap,
    ) -> Self {
        let mut vary_input = BTreeMap::new();
        for name in vary_names {
            let lower = name.to_ascii_lowercase();
            let mut values = request_headers.get_all(&lower).iter();
            let value = if values.next().is_none() {
                // The field NAME must participate even when the request omits
                // it; otherwise the refined key would equal the base index key.
                "\0missing".to_owned()
            } else {
                let joined = request_headers
                    .get_all(&lower)
                    .iter()
                    .map(|value| value.to_str().ok().map(str::trim))
                    .collect::<Option<Vec<_>>>();
                match joined {
                    Some(values) => values.join(","),
                    None => "\0invalid-header-value".to_owned(),
                }
            };
            vary_input.insert(lower, value);
        }
        Self {
            method: method.to_owned(),
            host: host.to_owned(),
            path: path.to_owned(),
            query: query.unwrap_or_default().to_owned(),
            variant: String::new(),
            custom_identity: String::new(),
            vary_input,
        }
    }

    /// Record the nginx slice identity (`bytes=<start>-<end>`) on this key.
    /// Two slices of the same object never share a cache entry, exactly like
    /// nginx's `proxy_cache_key "$uri|$slice_range"`.
    #[must_use]
    pub fn with_variant(mut self, variant: &str) -> Self {
        self.variant = variant.to_owned();
        self
    }

    #[must_use]
    pub fn with_custom_identity(mut self, identity: impl Into<String>) -> Self {
        self.custom_identity = identity.into();
        self
    }

    /// Stable hex digest for durable object filenames (`proxy_cache_path`).
    pub fn stable_hash_hex(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        if self.custom_identity.is_empty() {
            hasher.update(self.method.as_bytes());
            hasher.update([0]);
            hasher.update(self.host.as_bytes());
            hasher.update([0]);
            hasher.update(self.path.as_bytes());
            hasher.update([0]);
            hasher.update(self.query.as_bytes());
        } else {
            hasher.update(b"proxy-cache-key-v1");
            hasher.update([0]);
            hasher.update(self.custom_identity.as_bytes());
        }
        if !self.variant.is_empty() {
            hasher.update([0]);
            hasher.update(self.variant.as_bytes());
        }
        for (name, value) in &self.vary_input {
            hasher.update([0]);
            hasher.update(name.as_bytes());
            hasher.update([0]);
            hasher.update(value.as_bytes());
        }
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// Normalize a `Vary` response header into its field list.
///
/// `*` is retained: it means the response varies on factors beyond request
/// headers and MUST NOT enter a shared cache. Callers check
/// [`has_wildcard_vary`] before storing instead of silently turning it into an
/// empty list (which would make every request share one representation).
pub(crate) fn parse_vary_header(value: &str) -> Vec<String> {
    let mut names = value
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(|token| {
            if token.eq_ignore_ascii_case("*") {
                "*".to_owned()
            } else {
                token.to_ascii_lowercase()
            }
        })
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

/// Whether a normalized `Vary` list contains the uncacheable wildcard token.
pub(crate) fn has_wildcard_vary(vary: &[String]) -> bool {
    vary.iter().any(|name| name == "*")
}

impl CacheKey {
    /// The key without request-header `Vary` dimensions. This is the stable
    /// location of the small `Vary` index entry.
    #[must_use]
    pub fn base_identity(&self) -> Self {
        let mut base = self.clone();
        base.vary_input.clear();
        base
    }

    /// Refine a base key with the `Vary` dimensions of a stored index while
    /// retaining its configured custom identity and slice identity.
    #[must_use]
    pub fn vary_refined(&self, vary_names: &[String], headers: &axum::http::HeaderMap) -> Self {
        let mut refined = Self::new(
            &self.method,
            &self.host,
            &self.path,
            Some(&self.query),
            vary_names,
            headers,
        );
        refined.variant.clone_from(&self.variant);
        refined.custom_identity.clone_from(&self.custom_identity);
        refined
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderMap;

    use super::CacheKey;

    #[test]
    fn custom_cache_key_isolates_cookie_identities_and_slices() {
        let mut first_headers = HeaderMap::new();
        first_headers.insert("cookie", "session=alice".parse().expect("header"));
        let mut second_headers = HeaderMap::new();
        second_headers.insert("cookie", "session=bob".parse().expect("header"));
        let first = CacheKey::new("GET", "example.test", "/private", None, &[], &first_headers)
            .with_custom_identity("example.test/private/session=alice");
        let second = CacheKey::new("GET", "example.test", "/private", None, &[], &second_headers)
            .with_custom_identity("example.test/private/session=bob");
        assert_ne!(first.stable_hash_hex(), second.stable_hash_hex());

        let first_slice = first.clone().with_variant("bytes=0-1023");
        let second_slice = first.with_variant("bytes=1024-2047");
        assert_ne!(first_slice.stable_hash_hex(), second_slice.stable_hash_hex());
    }

    #[test]
    fn structural_keys_remain_stable_when_no_custom_template_is_declared() {
        let headers = HeaderMap::new();
        let key = CacheKey::new("GET", "example.test", "/public", Some("a=1"), &[], &headers);
        assert!(key.custom_identity.is_empty());
        assert_eq!(
            key.stable_hash_hex(),
            CacheKey::new("GET", "example.test", "/public", Some("a=1"), &[], &headers)
                .stable_hash_hex()
        );
    }
}
