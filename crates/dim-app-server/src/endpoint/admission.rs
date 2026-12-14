use sha2::Digest;

use super::config::{Credentials, normalize_fingerprint};

#[derive(Debug, Clone)]
pub(crate) struct Presented {
    pub bearer: Option<String>,
    pub certificate: Option<Vec<u8>>,
}

impl Presented {
    pub(crate) fn matches(&self, expected: &Credentials) -> bool {
        match (expected, self) {
            (
                Credentials::BearerToken(expected),
                Presented {
                    bearer: Some(presented),
                    ..
                },
            ) => presented.as_str() == expected.as_str(),
            (
                Credentials::CertificateFingerprint(expected),
                Presented {
                    certificate: Some(presented),
                    ..
                },
            ) => certificate_fingerprint(presented) == normalize_fingerprint(expected),
            _ => false,
        }
    }
}

pub(crate) fn certificate_fingerprint(der: &[u8]) -> String {
    let digest = sha2::Sha256::digest(der);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn log_safe(error: &rutis_bridge::channel::ConnectError) -> String {
    use rutis_bridge::channel::ConnectError;
    let refuse = |reason: &str| {
        let Some(at) = reason.find(": upgrade refused with ") else {
            return reason.to_owned();
        };
        let head = at + ": upgrade refused with ".len();
        match reason[head..].find(": ") {
            Some(cut) => reason[..head + cut].to_owned(),
            None => reason.to_owned(),
        }
    };
    match error {
        ConnectError::AuthRejected { .. } => "the far end refused the credentials".to_owned(),
        ConnectError::Retryable { reason } => format!("retryable: {}", refuse(reason)),
        ConnectError::Incompatible { reason } => format!("incompatible: {}", refuse(reason)),
    }
}
