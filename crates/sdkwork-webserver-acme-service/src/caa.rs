//! ACME directory profile re-exports.
//!
//! The CA capability/CAA table and directory URL normalization live in
//! `sdkwork-open-acme`; the ACME service keeps its existing public API here.

pub use sdkwork_open_acme::caa::{
    AcmeDirectoryProfile, acme_directory_ca_profile, acme_directory_profile,
};
pub(crate) use sdkwork_open_acme::caa::{
    CA_PROFILE_LETS_ENCRYPT_PRODUCTION, CA_PROFILE_LETS_ENCRYPT_STAGING,
};
#[cfg(test)]
pub(crate) use sdkwork_open_acme::caa::{
    LETS_ENCRYPT_PRODUCTION_DIRECTORY, LETS_ENCRYPT_STAGING_DIRECTORY,
};

#[cfg(test)]
mod tests {
    use super::{
        acme_directory_ca_profile, acme_directory_profile, CA_PROFILE_LETS_ENCRYPT_PRODUCTION,
        CA_PROFILE_LETS_ENCRYPT_STAGING, LETS_ENCRYPT_PRODUCTION_DIRECTORY,
        LETS_ENCRYPT_STAGING_DIRECTORY,
    };

    #[test]
    fn resolves_the_ca_identity_from_the_directory_url() {
        assert_eq!(
            acme_directory_profile("https://acme-v02.api.letsencrypt.org/directory")
                .expect("Let's Encrypt production")
                .issuer_domains,
            ["letsencrypt.org"]
        );
        assert_eq!(
            acme_directory_profile("https://acme-staging-v02.api.letsencrypt.org/directory")
                .expect("Let's Encrypt staging")
                .issuer_domains,
            ["letsencrypt.org"]
        );
        assert_eq!(
            acme_directory_profile("https://dv.acme-v02.api.pki.goog/directory")
                .expect("Google Trust Services")
                .issuer_domains,
            ["pki.goog"]
        );
    }

    #[test]
    fn a_ca_with_several_recognized_identities_keeps_all_of_them() {
        // ZeroSSL authorizes the Sectigo/Entrust family. Collapsing this to a
        // single value would refuse issuance for a correctly configured zone
        // that pins `sectigo.com`.
        let profile = acme_directory_profile("https://acme.zerossl.com/v2/DV90").expect("ZeroSSL");
        assert!(profile.issuer_domains.contains(&"sectigo.com"));
        assert!(profile.issuer_domains.contains(&"affirmtrust.com"));
        // The product name is not one of the CA's CAA identities.
        assert!(!profile.issuer_domains.contains(&"zerossl.com"));
    }

    #[test]
    fn capability_flags_record_what_each_directory_can_actually_issue() {
        let lets_encrypt =
            acme_directory_profile("https://acme-v02.api.letsencrypt.org/directory").expect("LE");
        assert!(lets_encrypt.supports_wildcard);
        assert!(lets_encrypt.supports_multi_domain);

        let buypass =
            acme_directory_profile("https://api.buypass.com/acme/directory").expect("Buypass");
        assert!(!buypass.supports_wildcard);

        let ssl_com =
            acme_directory_profile("https://acme.ssl.com/sslcom-dv-ecc").expect("SSL.com");
        assert!(!ssl_com.supports_wildcard);
        assert!(!ssl_com.supports_multi_domain);
    }

    #[test]
    fn normalization_accepts_the_spellings_operators_actually_write() {
        for spelling in [
            "  HTTPS://ACME-V02.API.LETSENCRYPT.ORG/directory  ",
            "https://acme-v02.api.letsencrypt.org/directory/",
        ] {
            assert!(
                acme_directory_profile(spelling).is_some(),
                "must normalize {spelling}"
            );
        }
    }

    #[test]
    fn a_case_folded_path_does_not_match() {
        // ACME directory paths are case-sensitive. Normalizing the whole URL to
        // lower case would match `/v2/dv90` against the real `/v2/DV90` and
        // silently profile the wrong directory.
        assert!(acme_directory_profile("https://acme.zerossl.com/v2/dv90").is_none());
        assert!(acme_directory_profile("https://acme.zerossl.com/v2/DV90").is_some());
    }

    #[test]
    fn a_non_http_scheme_is_not_a_directory() {
        for not_a_url in ["not-a-url", "acme-v02.api.letsencrypt.org/directory", "://"] {
            assert!(acme_directory_profile(not_a_url).is_none(), "{not_a_url}");
        }
    }

    #[test]
    fn an_unknown_directory_is_not_evaluable_rather_than_authorized() {
        for unknown in [
            "",
            "https://acme.example.test/directory",
            // A lookalike host must not match the Let's Encrypt entry.
            "https://acme-v02.api.letsencrypt.org.evil.test/directory",
            // The API host is not the issuer domain.
            "https://letsencrypt.org",
        ] {
            assert!(acme_directory_profile(unknown).is_none(), "{unknown}");
        }
    }

    #[test]
    fn lets_encrypt_directories_name_their_wire_ca_profile() {
        assert_eq!(
            acme_directory_ca_profile(LETS_ENCRYPT_PRODUCTION_DIRECTORY),
            Some(CA_PROFILE_LETS_ENCRYPT_PRODUCTION)
        );
        assert_eq!(
            acme_directory_ca_profile(LETS_ENCRYPT_STAGING_DIRECTORY),
            Some(CA_PROFILE_LETS_ENCRYPT_STAGING)
        );
        // Operator spellings of one URL must not change the answer.
        assert_eq!(
            acme_directory_ca_profile("HTTPS://ACME-V02.API.LETSENCRYPT.ORG/directory/"),
            Some(CA_PROFILE_LETS_ENCRYPT_PRODUCTION)
        );
    }

    #[test]
    fn a_directory_without_a_wire_ca_profile_is_left_to_the_caller() {
        // Custom and third-party ACME endpoints are not Let's Encrypt and must
        // not be labelled with a Let's Encrypt profile.
        for not_lets_encrypt in [
            "https://acme.example.test/directory",
            "https://acme.zerossl.com/v2/DV90",
            "not-a-url",
        ] {
            assert!(
                acme_directory_ca_profile(not_lets_encrypt).is_none(),
                "{not_lets_encrypt}"
            );
        }
    }

    #[test]
    fn the_ca_profile_urls_stay_in_the_directory_table() {
        // The mapping and the capability table answer two questions about the
        // same two URLs; if one of them leaves the table the other still
        // claims knowledge it no longer has.
        for url in [
            LETS_ENCRYPT_PRODUCTION_DIRECTORY,
            LETS_ENCRYPT_STAGING_DIRECTORY,
        ] {
            assert!(acme_directory_profile(url).is_some(), "{url}");
        }
    }
}
