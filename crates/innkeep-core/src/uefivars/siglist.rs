// SPDX-License-Identifier: GPL-2.0-or-later
//! EFI signature lists, the format of the Secure Boot databases (PK, KEK,
//! db, dbx): X.509 certificates and SHA-256 hashes, each with an owner GUID.

use super::{Guid, EFI_CERT_SHA256, EFI_CERT_X509};

/// guid type, list size (u32), header size (u32), signature size (u32)
const LIST_HEADER: usize = 28;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SigList {
    /// (owner, DER certificate)
    pub x509: Vec<(Guid, Vec<u8>)>,
    /// (owner, SHA-256 hash)
    pub sha256: Vec<(Guid, [u8; 32])>,
}

fn u32_at(b: &[u8], at: usize) -> usize {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes")) as usize
}

impl SigList {
    /// Adds the entries in `data`, skipping duplicates. Stops at the first
    /// malformed list, like edk2 and QEMU.
    pub fn parse(&mut self, mut data: &[u8]) {
        while data.len() >= LIST_HEADER {
            let kind: Guid = data[..16].try_into().expect("16 bytes");
            let list_size = u32_at(data, 16);
            let header_size = u32_at(data, 20);
            let sig_size = u32_at(data, 24);
            if list_size < LIST_HEADER || list_size > data.len() || sig_size <= 16 {
                break;
            }
            let Some(mut start) = LIST_HEADER.checked_add(header_size) else {
                break;
            };
            let list = &data[..list_size];
            if kind == EFI_CERT_X509 {
                if start + sig_size != list_size {
                    break;
                }
                let owner: Guid = list[start..start + 16].try_into().expect("16 bytes");
                let cert = list[start + 16..start + sig_size].to_vec();
                if !self.x509.iter().any(|(_, c)| *c == cert) {
                    self.x509.push((owner, cert));
                }
            } else if kind == EFI_CERT_SHA256 {
                if sig_size != 16 + 32 || start + sig_size > list_size {
                    break;
                }
                while start + sig_size <= list_size {
                    let owner: Guid = list[start..start + 16].try_into().expect("16 bytes");
                    let hash: [u8; 32] = list[start + 16..start + 48].try_into().expect("32 bytes");
                    if !self.sha256.iter().any(|(_, h)| *h == hash) {
                        self.sha256.push((owner, hash));
                    }
                    start += sig_size;
                }
            }
            // Other types (SHA-384, RSA keys...) are ignored, as in QEMU.
            data = &data[list_size..];
        }
    }

    /// The lists as bytes: one list per certificate, one for all hashes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let header = |out: &mut Vec<u8>, kind: &Guid, list: usize, sig: usize| {
            out.extend_from_slice(kind);
            out.extend((list as u32).to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend((sig as u32).to_le_bytes());
        };
        for (owner, cert) in &self.x509 {
            let sig = 16 + cert.len();
            header(&mut out, &EFI_CERT_X509, LIST_HEADER + sig, sig);
            out.extend_from_slice(owner);
            out.extend_from_slice(cert);
        }
        if !self.sha256.is_empty() {
            header(
                &mut out,
                &EFI_CERT_SHA256,
                LIST_HEADER + 48 * self.sha256.len(),
                48,
            );
            for (owner, hash) in &self.sha256 {
                out.extend_from_slice(owner);
                out.extend_from_slice(hash);
            }
        }
        out
    }
}

/// An append write: the old lists plus the new entries, without duplicates.
pub fn merge(old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut s = SigList::default();
    s.parse(old);
    s.parse(new);
    s.to_bytes()
}

/// The certificates in a signature list.
pub fn certificates(data: &[u8]) -> Vec<Vec<u8>> {
    let mut s = SigList::default();
    s.parse(data);
    s.x509.into_iter().map(|(_, c)| c).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_drops_duplicates() {
        let mut a = SigList::default();
        a.x509.push(([1; 16], vec![0x30, 1, 2]));
        a.sha256.push(([2; 16], [7; 32]));
        let mut b = SigList::default();
        b.x509.push(([1; 16], vec![0x30, 1, 2]));
        b.sha256.push(([2; 16], [8; 32]));
        let merged = merge(&a.to_bytes(), &b.to_bytes());
        let mut m = SigList::default();
        m.parse(&merged);
        assert_eq!(m.x509.len(), 1);
        assert_eq!(m.sha256.len(), 2);
    }
}
