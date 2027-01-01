//! Who a Bambu Lab printer is. Its certificate is signed by Bambu Lab and has its serial number as its name. Older
//! printers have one of X.509's first version, which the usual check does not read, so it is checked here.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme, version};
use x509_parser::prelude::{FromDer, X509Certificate};

/// Bambu Lab's own certificates, which are public. The first three stand on their own. The others are signed by them,
/// and are here because newer printers may not send them along.
const BAMBU_LAB: &[u8] = include_bytes!("bambu_lab.pem");

/// A printer's certificate, the one for its model, and two above that.
const LONGEST_CHAIN: usize = 4;

/// For connections to the printer with this serial number, and no other.
pub fn config(serial: &str, also: &[Vec<u8>]) -> Result<ClientConfig, String> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier = Verifier::new(serial, also, &provider)?;

    // Some printers never answer when they are offered TLS 1.3.
    let config = ClientConfig::builder_with_provider(provider).with_protocol_versions(&[&version::TLS12]);
    let config = config.map_err(|error| error.to_string())?;

    Ok(config.dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth())
}

#[derive(Debug)]
struct Verifier {
    serial: String,
    algorithms: WebPkiSupportedAlgorithms,

    /// Trusted as they are.
    roots: Vec<CertificateDer<'static>>,

    /// Trusted only when a root has signed them.
    between: Vec<CertificateDer<'static>>,
}

impl Verifier {
    fn new(serial: &str, also: &[Vec<u8>], provider: &CryptoProvider) -> Result<Self, String> {
        let known: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(BAMBU_LAB).collect();
        let known = known.map_err(|error| error.to_string())?;
        let (mut roots, mut between) = (vec![], vec![]);

        for certificate in known {
            let parsed = parse(&certificate).map_err(|error| error.to_string())?;
            let stands_alone = parsed.subject().as_raw() == parsed.issuer().as_raw();

            if stands_alone { roots.push(certificate) } else { between.push(certificate) }
        }

        for certificate in also {
            let certificate = CertificateDer::from(certificate.clone());
            parse(&certificate).map_err(|_| "the certificate to trust can't be read")?;
            roots.push(certificate);
        }

        Ok(Self { serial: serial.into(), algorithms: provider.signature_verification_algorithms, roots, between })
    }

    /// Whether the key of one has signed the other. Any of the strong ways to sign will do.
    fn signed(&self, by: &X509Certificate, what: &X509Certificate) -> bool {
        let key = by.public_key().subject_public_key.as_ref();
        let (content, signature) = (what.tbs_certificate.as_ref(), what.signature_value.as_ref());

        what.issuer().as_raw() == by.subject().as_raw()
            && self.algorithms.all.iter().any(|how| how.verify_signature(key, content, signature).is_ok())
    }

    fn check_chain(&self, printer: &CertificateDer, sent: &[CertificateDer], now: i64) -> Result<(), Error> {
        let roots = self.roots.iter().map(parse).collect::<Result<Vec<_>, _>>()?;

        // What can't be read can't be part of the chain either.
        let between: Vec<_> = sent.iter().chain(&self.between).filter_map(|one| parse(one).ok()).collect();

        let mut current = parse(printer)?;

        for below in 0..LONGEST_CHAIN {
            if !in_time(&current, now) {
                return Err(no("its certificate is out of date, or this computer's clock is wrong"));
            }

            if roots.iter().any(|root| self.signed(root, &current)) {
                return Ok(());
            }

            let next = between.iter().find(|one| may_sign(one, below) && self.signed(one, &current));
            let Some(next) = next else { break };
            current = next.clone();
        }

        Err(no("its certificate is not from Bambu Lab, or from a part of it that CrabPrint does not know yet"))
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        printer: &CertificateDer<'_>,
        sent: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check_chain(printer, sent, now.as_secs().try_into().unwrap_or(i64::MAX))?;

        let parsed = parse(printer)?;
        let mut names = parsed.subject().iter_common_name();

        match (names.next().and_then(|name| name.as_str().ok()), names.next()) {
            (Some(name), None) if name == self.serial => Ok(ServerCertVerified::assertion()),
            _ => Err(no("it is a printer with another serial number")),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        printer: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let printer = parse(printer)?;
        let key = printer.public_key().subject_public_key.as_ref();

        let ways = self.algorithms.mapping.iter().filter(|(scheme, _)| *scheme == signed.scheme);
        let mut ways = ways.flat_map(|(_, ways)| ways.iter());

        match ways.any(|how| how.verify_signature(key, message, signed.signature()).is_ok()) {
            true => Ok(HandshakeSignatureValid::assertion()),
            false => Err(no("it does not have the key of its certificate")),
        }
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _printer: &CertificateDer<'_>,
        _signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(no("TLS 1.3 was not asked for"))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn parse<'a>(certificate: &'a CertificateDer) -> Result<X509Certificate<'a>, Error> {
    match X509Certificate::from_der(certificate) {
        Ok(([], parsed)) => Ok(parsed),
        _ => Err(no("its certificate can't be read")),
    }
}

fn in_time(certificate: &X509Certificate, now: i64) -> bool {
    let validity = certificate.validity();

    (validity.not_before.timestamp()..=validity.not_after.timestamp()).contains(&now)
}

/// Whether it is made for signing others, with this many between it and the printer's own. Without this, whoever takes
/// the key out of one printer could make certificates for all.
fn may_sign(certificate: &X509Certificate, below: usize) -> bool {
    let Ok(Some(basics)) = certificate.basic_constraints() else { return false };

    let usage = match certificate.key_usage() {
        Ok(Some(usage)) => usage.value.key_cert_sign(),
        Ok(None) => true,
        Err(_) => false,
    };

    usage && basics.value.ca && basics.value.path_len_constraint.is_none_or(|longest| below <= longest as usize)
}

fn no(why: &str) -> Error {
    Error::General(why.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_built_in_hangs_together() {
        let provider = aws_lc_rs::default_provider();
        let verifier = Verifier::new("serial", &[], &provider).unwrap();

        assert_eq!((verifier.roots.len(), verifier.between.len()), (3, 4));

        let in_2027 = 1_800_000_000;

        for model in &verifier.between {
            assert!(may_sign(&parse(model).unwrap(), 0));
            assert!(verifier.check_chain(model, &[], in_2027).is_ok());
            assert!(verifier.check_chain(model, &[], 0).is_err(), "out of date");
        }
    }
}
