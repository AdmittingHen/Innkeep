// SPDX-License-Identifier: GPL-2.0-or-later
//! PKCS#7 (CMS SignedData) signature checks for authenticated variable
//! writes: the signature must be valid over the variable's signed bytes,
//! and the signer's certificate must lead, through valid certificate
//! signatures, to a trusted certificate. RSA with SHA-1/256/384/512, as
//! UEFI uses. Certificate validity dates aren't checked (firmware has no
//! trusted clock; edk2 and QEMU don't check them either).

use cms::cert::CertificateChoices;
use cms::content_info::ContentInfo;
use cms::signed_data::{SignedData, SignerIdentifier};
use der::asn1::OctetString;
use der::oid::ObjectIdentifier;
use der::{Decode, Encode};
use rsa::pkcs8::DecodePublicKey;
use rsa::{Pkcs1v15Sign, RsaPublicKey};
use sha2::Digest;
use x509_cert::Certificate;

const OID_SIGNED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
const OID_MESSAGE_DIGEST: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");
const OID_SHA1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.14.3.2.26");
const OID_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
const OID_SHA384: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.2");
const OID_SHA512: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.3");
const OID_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const OID_SHA1_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.5");
const OID_SHA256_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
const OID_SHA384_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.12");
const OID_SHA512_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.13");
const OID_BASIC_CONSTRAINTS: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.19");
const OID_COMMON_NAME: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.3");

/// How far a chain may go from the signer to a trusted certificate.
const MAX_CHAIN: usize = 8;

/// What to trust.
pub enum Trust<'a> {
    /// The signer must lead to one of these certificates (DER).
    Anchors(&'a [Vec<u8>]),
    /// Any signer, leading to the last certificate in the signature (the
    /// root it presents). Returns a digest of the signer's name and that
    /// root, which later writes must match.
    FirstSigner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    fn from_oid(oid: &ObjectIdentifier) -> Option<Self> {
        Some(match *oid {
            OID_SHA1 | OID_SHA1_RSA => Hash::Sha1,
            OID_SHA256 | OID_SHA256_RSA => Hash::Sha256,
            OID_SHA384 | OID_SHA384_RSA => Hash::Sha384,
            OID_SHA512 | OID_SHA512_RSA => Hash::Sha512,
            _ => return None,
        })
    }

    fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Hash::Sha1 => sha1::Sha1::digest(data).to_vec(),
            Hash::Sha256 => sha2::Sha256::digest(data).to_vec(),
            Hash::Sha384 => sha2::Sha384::digest(data).to_vec(),
            Hash::Sha512 => sha2::Sha512::digest(data).to_vec(),
        }
    }

    fn padding(self) -> Pkcs1v15Sign {
        match self {
            Hash::Sha1 => Pkcs1v15Sign::new::<sha1::Sha1>(),
            Hash::Sha256 => Pkcs1v15Sign::new::<sha2::Sha256>(),
            Hash::Sha384 => Pkcs1v15Sign::new::<sha2::Sha384>(),
            Hash::Sha512 => Pkcs1v15Sign::new::<sha2::Sha512>(),
        }
    }
}

#[derive(Debug)]
pub struct Invalid(pub &'static str);

/// Verifies an RSA PKCS#1 v1.5 signature over `hashed` with `cert`'s key.
fn rsa_verify(cert: &Certificate, hash: Hash, hashed: &[u8], sig: &[u8]) -> Result<(), Invalid> {
    let spki = &cert.tbs_certificate.subject_public_key_info;
    if spki.algorithm.oid != OID_RSA {
        return Err(Invalid("not an RSA key"));
    }
    let der = spki.to_der().map_err(|_| Invalid("bad key"))?;
    let key = RsaPublicKey::from_public_key_der(&der).map_err(|_| Invalid("bad RSA key"))?;
    key.verify(hash.padding(), hashed, sig)
        .map_err(|_| Invalid("bad signature"))
}

/// Was `cert` signed by `issuer`?
fn issued_by(cert: &Certificate, issuer: &Certificate) -> bool {
    let (Ok(want), Ok(have)) = (
        cert.tbs_certificate.issuer.to_der(),
        issuer.tbs_certificate.subject.to_der(),
    ) else {
        return false;
    };
    if want != have {
        return false;
    }
    let Some(hash) = Hash::from_oid(&cert.signature_algorithm.oid) else {
        return false;
    };
    let Ok(tbs) = cert.tbs_certificate.to_der() else {
        return false;
    };
    let Some(sig) = cert.signature.as_bytes() else {
        return false;
    };
    rsa_verify(issuer, hash, &hash.digest(&tbs), sig).is_ok()
}

/// Is `cert` a CA (basicConstraints cA = true)?
fn is_ca(cert: &Certificate) -> bool {
    use x509_cert::ext::pkix::BasicConstraints;
    cert.tbs_certificate
        .extensions
        .iter()
        .flatten()
        .find(|e| e.extn_id == OID_BASIC_CONSTRAINTS)
        .and_then(|e| BasicConstraints::from_der(e.extn_value.as_bytes()).ok())
        .is_some_and(|bc| bc.ca)
}

/// Does `cert` lead to a trusted certificate, through `bag`?
fn chains(cert: &Certificate, bag: &[Certificate], anchors: &[Certificate], depth: usize) -> bool {
    if depth > MAX_CHAIN {
        return false;
    }
    let Ok(der) = cert.to_der() else { return false };
    if anchors
        .iter()
        .any(|a| a.to_der().ok().as_deref() == Some(&der[..]))
    {
        return true;
    }
    if anchors.iter().any(|a| issued_by(cert, a)) {
        return true;
    }
    bag.iter().any(|b| {
        b.to_der().ok().as_deref() != Some(&der[..])
            && is_ca(b)
            && issued_by(cert, b)
            && chains(b, bag, anchors, depth + 1)
    })
}

fn parse_signed_data(der: &[u8]) -> Result<SignedData, Invalid> {
    // UEFI usually carries bare SignedData; accept a ContentInfo wrapper too.
    if let Ok(ci) = ContentInfo::from_der(der) {
        if ci.content_type == OID_SIGNED_DATA {
            return ci
                .content
                .decode_as::<SignedData>()
                .map_err(|_| Invalid("bad SignedData"));
        }
    }
    SignedData::from_der(der).map_err(|_| Invalid("not PKCS#7 SignedData"))
}

fn common_name(cert: &Certificate) -> Vec<u8> {
    for rdn in cert.tbs_certificate.subject.0.iter() {
        for atv in rdn.0.iter() {
            if atv.oid == OID_COMMON_NAME {
                return atv.value.value().to_vec();
            }
        }
    }
    Vec::new()
}

/// Checks `signature` (DER PKCS#7) over `content`. On success returns, for
/// [`Trust::FirstSigner`], the signer digest.
pub fn verify(signature: &[u8], content: &[u8], trust: Trust) -> Result<Option<Vec<u8>>, Invalid> {
    let sd = parse_signed_data(signature)?;
    let bag: Vec<Certificate> = sd
        .certificates
        .iter()
        .flat_map(|set| set.0.iter())
        .filter_map(|c| match c {
            CertificateChoices::Certificate(cert) => Some(cert.clone()),
            _ => None,
        })
        .collect();
    let si = sd
        .signer_infos
        .0
        .iter()
        .next()
        .ok_or(Invalid("no signer"))?;

    // The signer's certificate.
    let signer = bag
        .iter()
        .find(|c| match &si.sid {
            SignerIdentifier::IssuerAndSerialNumber(ias) => {
                c.tbs_certificate.issuer == ias.issuer
                    && c.tbs_certificate.serial_number == ias.serial_number
            }
            SignerIdentifier::SubjectKeyIdentifier(_) => false,
        })
        .ok_or(Invalid("signer certificate missing"))?;

    // The signature, directly over the content or over signed attributes
    // that include the content's digest.
    let hash = Hash::from_oid(&si.digest_alg.oid).ok_or(Invalid("unsupported digest"))?;
    let content_digest = hash.digest(content);
    let hashed = match &si.signed_attrs {
        None => content_digest,
        Some(attrs) => {
            let md = attrs
                .iter()
                .find(|a| a.oid == OID_MESSAGE_DIGEST)
                .and_then(|a| a.values.iter().next())
                .and_then(|v| v.decode_as::<OctetString>().ok())
                .ok_or(Invalid("no message digest attribute"))?;
            if md.as_bytes() != content_digest.as_slice() {
                return Err(Invalid("content digest mismatch"));
            }
            hash.digest(&attrs.to_der().map_err(|_| Invalid("bad attributes"))?)
        }
    };
    let alg = &si.signature_algorithm.oid;
    if *alg != OID_RSA && Hash::from_oid(alg) != Some(hash) {
        return Err(Invalid("unsupported signature algorithm"));
    }
    rsa_verify(signer, hash, &hashed, si.signature.as_bytes())?;

    // The signer must be trusted.
    match trust {
        Trust::Anchors(anchors) => {
            let anchors: Vec<Certificate> = anchors
                .iter()
                .filter_map(|d| Certificate::from_der(d).ok())
                .collect();
            if chains(signer, &bag, &anchors, 0) {
                Ok(None)
            } else {
                Err(Invalid("signer not trusted"))
            }
        }
        Trust::FirstSigner => {
            let root = bag.last().ok_or(Invalid("no certificates"))?;
            if !chains(signer, &bag, std::slice::from_ref(root), 0) {
                return Err(Invalid("signer doesn't lead to its root"));
            }
            let root_der = root.to_der().map_err(|_| Invalid("bad certificate"))?;
            let mut h = sha2::Sha256::new();
            h.update(common_name(signer));
            h.update(sha2::Sha256::digest(&root_der));
            Ok(Some(h.finalize().to_vec()))
        }
    }
}
