// SPDX-License-Identifier: GPL-2.0-or-later
//! The variables themselves, and their JSON file (QEMU's format: version 2,
//! a list of {guid, name, attr, data, time?, digest?} with hex data), which
//! virt-fw-vars can read and write.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::policy::Policy;
use super::{
    str_equal, ucs2, EfiTime, Guid, Name, ATTR_NON_VOLATILE,
    ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS, MAX_STORAGE,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    pub guid: Guid,
    /// UCS-2, NUL-terminated.
    pub name: Name,
    pub attributes: u32,
    pub data: Vec<u8>,
    /// Timestamp of the last authenticated write.
    pub time: EfiTime,
    /// For authenticated variables other than Secure Boot keys: a digest of
    /// the signer's name and root certificate, which later writes must match.
    pub digest: Vec<u8>,
}

impl Variable {
    pub fn new(guid: Guid, name: Name, attributes: u32, data: Vec<u8>) -> Self {
        Self {
            guid,
            name,
            attributes,
            data,
            time: EfiTime::default(),
            digest: Vec::new(),
        }
    }

    /// Bytes this variable uses toward the storage limit.
    pub fn size(&self) -> u64 {
        // A fixed overhead per variable, like QEMU's struct size.
        (96 + self.name.len() * 2 + self.data.len() + self.digest.len()) as u64
    }
}

#[derive(Default)]
pub struct VariableStore {
    pub vars: Vec<Variable>,
    pub policies: Vec<Policy>,
}

#[derive(Serialize, Deserialize)]
struct JsonStore {
    version: u32,
    variables: Vec<JsonVariable>,
}

#[derive(Serialize, Deserialize)]
struct JsonVariable {
    guid: String,
    name: String,
    attr: u32,
    data: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    digest: Option<String>,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> io::Result<Vec<u8>> {
    if s.len() % 2 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "odd-length hex"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad hex"))
        })
        .collect()
}

/// "8be4df61-93ca-11d2-aa0d-00e098032b8c" to in-memory GUID bytes.
fn parse_guid(s: &str) -> io::Result<Guid> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, format!("bad GUID {s}"));
    let b = unhex(&s.replace('-', "")).map_err(|_| bad())?;
    if b.len() != 16 {
        return Err(bad());
    }
    let mut g = [0u8; 16];
    // The first three fields are stored little-endian.
    g[0..4].copy_from_slice(&[b[3], b[2], b[1], b[0]]);
    g[4..6].copy_from_slice(&[b[5], b[4]]);
    g[6..8].copy_from_slice(&[b[7], b[6]]);
    g[8..16].copy_from_slice(&b[8..16]);
    Ok(g)
}

fn format_guid(g: &Guid) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{}-{}",
        g[3],
        g[2],
        g[1],
        g[0],
        g[5],
        g[4],
        g[7],
        g[6],
        hex(&g[8..10]),
        hex(&g[10..16])
    )
}

impl VariableStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn find(&self, guid: &Guid, name: &[u16]) -> Option<usize> {
        self.vars
            .iter()
            .position(|v| v.guid == *guid && str_equal(&v.name, name) && !v.data.is_empty())
    }

    pub fn get(&self, guid: &Guid, name: &[u16]) -> Option<&Variable> {
        self.find(guid, name).map(|i| &self.vars[i])
    }

    /// Sets a variable directly (no checks): for the service's own
    /// variables (SecureBoot, SetupMode...).
    pub fn set(&mut self, guid: Guid, name: &str, attributes: u32, data: Vec<u8>) {
        let name = ucs2(name);
        if let Some(i) = self.find(&guid, &name) {
            self.vars.remove(i);
        }
        self.vars.push(Variable::new(guid, name, attributes, data));
    }

    pub fn clear_volatile(&mut self) {
        self.vars.retain(|v| v.attributes & ATTR_NON_VOLATILE != 0);
    }

    pub fn used_storage(&self) -> u64 {
        self.vars.iter().map(Variable::size).sum::<u64>()
            + self
                .policies
                .iter()
                .map(|p| p.entry.len() as u64)
                .sum::<u64>()
    }

    pub fn free_storage(&self) -> u64 {
        MAX_STORAGE.saturating_sub(self.used_storage())
    }

    /// Reads a JSON variable store. A missing or empty file is an empty store.
    pub fn load_json(path: &Path) -> io::Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(e),
        };
        if text.trim().is_empty() {
            return Ok(Self::new());
        }
        Self::from_json(&text)
    }

    pub fn from_json(text: &str) -> io::Result<Self> {
        let js: JsonStore = serde_json::from_str(text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut store = Self::new();
        for v in js.variables {
            let mut var =
                Variable::new(parse_guid(&v.guid)?, ucs2(&v.name), v.attr, unhex(&v.data)?);
            if let Some(t) = v.time {
                let t = unhex(&t)?;
                if t.len() == 16 {
                    var.time = EfiTime(t.try_into().expect("16 bytes"));
                }
            }
            if let Some(d) = v.digest {
                var.digest = unhex(&d)?;
            }
            if var.data.is_empty() {
                continue;
            }
            store.vars.push(var);
        }
        Ok(store)
    }

    pub fn to_json(&self) -> String {
        let variables = self
            .vars
            .iter()
            .filter(|v| v.attributes & ATTR_NON_VOLATILE != 0)
            .map(|v| {
                let n = super::strlen(&v.name);
                let name = String::from_utf16_lossy(&v.name[..n]);
                let authenticated = v.attributes & ATTR_TIME_BASED_AUTHENTICATED_WRITE_ACCESS != 0;
                JsonVariable {
                    guid: format_guid(&v.guid),
                    name,
                    attr: v.attributes,
                    data: hex(&v.data),
                    time: authenticated.then(|| hex(&v.time.0)),
                    digest: (authenticated && !v.digest.is_empty()).then(|| hex(&v.digest)),
                }
            })
            .collect();
        serde_json::to_string_pretty(&JsonStore {
            version: 2,
            variables,
        })
        .expect("serializable")
    }

    /// Writes the store atomically (temporary file, then rename).
    pub fn save_json(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, self.to_json())?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uefivars::EFI_GLOBAL_VARIABLE;

    #[test]
    fn guid_text_round_trip() {
        let g = parse_guid("8be4df61-93ca-11d2-aa0d-00e098032b8c").unwrap();
        assert_eq!(g, EFI_GLOBAL_VARIABLE);
        assert_eq!(format_guid(&g), "8be4df61-93ca-11d2-aa0d-00e098032b8c");
    }

    #[test]
    fn json_round_trip_keeps_only_non_volatile() {
        let mut s = VariableStore::new();
        s.set(EFI_GLOBAL_VARIABLE, "BootOrder", 7, vec![1, 0]);
        s.set(EFI_GLOBAL_VARIABLE, "SecureBoot", 6, vec![1]);
        let back = VariableStore::from_json(&s.to_json()).unwrap();
        assert_eq!(back.vars.len(), 1);
        assert_eq!(back.vars[0].name, ucs2("BootOrder"));
        assert_eq!(back.vars[0].data, vec![1, 0]);
    }
}
