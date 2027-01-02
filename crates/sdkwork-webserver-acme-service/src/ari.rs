// ACME Renewal Information (ARI, RFC 9773) lookup.
//
// The CA publishes a suggested renewal window per certificate; the control
// plane records it on the certificate aggregate so the due-renewal scheduler
// prefers the CA window over the fixed `renew_before_days` fallback.

use sdkwork_open_acme::ari::{certificate_identifier_from_pem, CertificateIdentifierError};
use sdkwork_open_acme::instant_acme::Error as InstantAcmeError;

use crate::{AcmeServiceError, AcmeServiceResult, CertificateIssuer};

/// CA-suggested renewal window (RFC 9773 §4.2), serialized RFC 3339.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AriRenewalWindow {
    pub window_start: String,
    pub window_end: String,
}

impl CertificateIssuer {
    /// Queries the CA-suggested renewal window for the leaf of `cert_pem`.
    ///
    /// Returns `None` when the CA does not support ARI (`Error::Unsupported`),
    /// so the fixed renewal window remains the fallback. Any other failure is
    /// reported to the caller.
    pub async fn renewal_info(
        &self,
        cert_pem: &str,
    ) -> AcmeServiceResult<Option<AriRenewalWindow>> {
        // Self-bounded like issuance and revocation: the renewal-cycle
        // watchdog drops hung cycles, but the lookup itself must fail within
        // the issuer's operation timeout so a stalled CA never pins a worker
        // batch past its lease.
        match tokio::time::timeout(self.operation_timeout, self.renewal_info_inner(cert_pem)).await
        {
            Ok(result) => result,
            Err(_) => Err(AcmeServiceError::provider(format!(
                "ACME ARI lookup timed out after {} ms",
                self.operation_timeout.as_millis()
            ))),
        }
    }

    async fn renewal_info_inner(
        &self,
        cert_pem: &str,
    ) -> AcmeServiceResult<Option<AriRenewalWindow>> {
        let certificate_id =
            certificate_identifier_from_pem(cert_pem).map_err(|error| match error {
                CertificateIdentifierError::NotCertificate => AcmeServiceError::validation(
                    "certificate for ARI lookup must be a PEM certificate",
                ),
                other => AcmeServiceError::Internal(other.to_string()),
            })?;
        let credentials = self
            .account_store
            .load(&self.config.directory_url)
            .await?
            .ok_or_else(|| {
                AcmeServiceError::provider(
                    "no ACME account exists for the configured CA; cannot query renewal information",
                )
            })?;
        let account = sdkwork_open_acme::instant_acme::Account::builder_with_http(
            self.client_factory.build()?,
        )
        .from_credentials(credentials)
        .await
        .map_err(|error| {
            AcmeServiceError::provider(format!("restore ACME account for ARI lookup: {error}"))
        })?;
        let (renewal_info, _) = match account.renewal_info(&certificate_id).await {
            Ok(renewal_info) => renewal_info,
            Err(InstantAcmeError::Unsupported(_)) => return Ok(None),
            Err(error) => {
                return Err(AcmeServiceError::provider(format!(
                    "ACME renewal information lookup failed: {error}"
                )));
            }
        };
        Ok(Some(AriRenewalWindow {
            window_start: renewal_info.suggested_window.start.to_string(),
            window_end: renewal_info.suggested_window.end.to_string(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
    use x509_parser::extensions::ParsedExtension;
    use x509_parser::pem::parse_x509_pem;

    fn sample_certificate_pem() -> String {
        let mut params =
            CertificateParams::new(vec!["dev.localhost".to_string()]).expect("certificate params");
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "dev.localhost");
        params.use_authority_key_identifier_extension = true;
        let key = KeyPair::generate().expect("generate key");
        params.self_signed(&key).expect("self-sign").pem()
    }

    #[test]
    fn ari_identifier_derivation_matches_certificate_evidence() {
        let cert_pem = sample_certificate_pem();
        let identifier = certificate_identifier_from_pem(&cert_pem).expect("derive identifier");
        let (_, pem) = parse_x509_pem(cert_pem.as_bytes()).expect("parse PEM");
        let cert = pem.parse_x509().expect("parse certificate");
        let authority_key_identifier = cert
            .extensions()
            .iter()
            .find_map(|extension| match extension.parsed_extension() {
                ParsedExtension::AuthorityKeyIdentifier(identifier) => {
                    identifier.key_identifier.clone()
                }
                _ => None,
            })
            .expect("self-signed certificate carries an AKI");
        assert!(!authority_key_identifier.0.is_empty());
        let serial = cert.raw_serial();
        assert!(!serial.is_empty());
        let expected_aki = URL_SAFE_NO_PAD.encode(authority_key_identifier.0);
        let expected_serial = URL_SAFE_NO_PAD.encode(serial);
        assert_eq!(
            identifier.authority_key_identifier.as_ref(),
            expected_aki.as_str()
        );
        assert_eq!(identifier.serial.as_ref(), expected_serial.as_str());
        assert!(identifier.authority_key_identifier.len() <= 128);
        assert!(!identifier.authority_key_identifier.contains('='));
        assert!(!identifier.serial.contains('='));
    }
}
