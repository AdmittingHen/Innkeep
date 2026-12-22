// SPDX-License-Identifier: GPL-2.0-or-later
//! Tests through the same messages the firmware sends. The signed updates
//! in testdata/ come from tools/uefivars/make-test-data.py (openssl).

use super::*;

const SET: u64 = 3;
const GET: u64 = 1;

fn service() -> UefiVars {
    let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
    let mut uv = UefiVars::new(mem, VariableStore::new(), None);
    uv.buf_size = MAX_BUFFER_SIZE;
    uv
}

/// A service in user mode, with the test PK enrolled.
fn with_pk() -> UefiVars {
    let mut uv = service();
    uv.store.set(
        EFI_GLOBAL_VARIABLE,
        "PK",
        0x27,
        include_bytes!("testdata/pk.esl").to_vec(),
    );
    auth::init(&mut uv);
    uv
}

fn request(
    function: u64,
    guid: &Guid,
    name: &str,
    attrs: u32,
    data: &[u8],
    data_size: u64,
) -> Vec<u8> {
    let name = ucs2_bytes(&ucs2(name));
    let mut b = Vec::new();
    b.extend(function.to_le_bytes());
    b.extend(0u64.to_le_bytes());
    b.extend_from_slice(guid);
    b.extend(data_size.to_le_bytes());
    b.extend((name.len() as u64).to_le_bytes());
    b.extend(attrs.to_le_bytes());
    b.extend(name);
    b.extend_from_slice(data);
    b
}

fn status_of(body: &[u8]) -> EfiStatus {
    u64::from_le_bytes(body[8..16].try_into().unwrap())
}

fn set(uv: &mut UefiVars, guid: &Guid, name: &str, attrs: u32, data: &[u8]) -> EfiStatus {
    let mut body = request(SET, guid, name, attrs, data, data.len() as u64);
    let len = body.len();
    body.resize(MAX_BUFFER_SIZE - 24, 0);
    assert_eq!(vars::dispatch(uv, &mut body, len), STS_SUCCESS);
    status_of(&body)
}

fn get(uv: &mut UefiVars, guid: &Guid, name: &str) -> Result<Vec<u8>, EfiStatus> {
    let room = vec![0u8; 8192];
    let mut body = request(GET, guid, name, 0, &room, room.len() as u64);
    let len = body.len();
    body.resize(MAX_BUFFER_SIZE - 24, 0);
    vars::dispatch(uv, &mut body, len);
    match status_of(&body) {
        EFI_SUCCESS => {
            let size = u64::from_le_bytes(body[32..40].try_into().unwrap()) as usize;
            let name_size = u64::from_le_bytes(body[40..48].try_into().unwrap()) as usize;
            let at = 16 + 36 + name_size;
            Ok(body[at..at + size].to_vec())
        }
        e => Err(e),
    }
}

fn sb_state(uv: &mut UefiVars) -> (u8, u8) {
    (
        get(uv, &EFI_GLOBAL_VARIABLE, "SetupMode").unwrap()[0],
        get(uv, &EFI_GLOBAL_VARIABLE, "SecureBoot").unwrap()[0],
    )
}

const SB_ATTRS: u32 = 0x27;

#[test]
fn plain_variables() {
    let mut uv = service();
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "Timeout", 7, &[5, 0]),
        EFI_SUCCESS
    );
    assert_eq!(
        get(&mut uv, &EFI_GLOBAL_VARIABLE, "Timeout"),
        Ok(vec![5, 0])
    );
    // Changing attributes isn't allowed; deleting is.
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "Timeout", 3, &[1]),
        EFI_INVALID_PARAMETER
    );
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "Timeout", 7, &[]),
        EFI_SUCCESS
    );
    assert_eq!(
        get(&mut uv, &EFI_GLOBAL_VARIABLE, "Timeout"),
        Err(EFI_NOT_FOUND)
    );
}

#[test]
fn boot_only_variables_hidden_from_the_os() {
    let mut uv = service();
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "BootSecret", 3, &[1]),
        EFI_SUCCESS
    );
    uv.exit_boot_service = true;
    assert_eq!(
        get(&mut uv, &EFI_GLOBAL_VARIABLE, "BootSecret"),
        Err(EFI_NOT_FOUND).or(Err(EFI_ACCESS_DENIED))
    );
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "BootSecret", 3, &[2]),
        EFI_ACCESS_DENIED
    );
}

#[test]
fn setup_mode_takes_keys_without_signatures() {
    let mut uv = service();
    assert_eq!(sb_state(&mut uv), (1, 0)); // setup mode, Secure Boot off
                                           // In setup mode db can be written with an empty signature.
    let mut unsigned = include_bytes!("testdata/db.auth")[..16].to_vec(); // timestamp
    unsigned.extend(24u32.to_le_bytes());
    unsigned.extend(0x0200u16.to_le_bytes());
    unsigned.extend(0x0EF1u16.to_le_bytes());
    unsigned.extend_from_slice(&EFI_CERT_TYPE_PKCS7);
    unsigned.extend_from_slice(include_bytes!("testdata/pk.esl"));
    assert_eq!(
        set(
            &mut uv,
            &EFI_IMAGE_SECURITY_DATABASE,
            "db",
            SB_ATTRS,
            &unsigned
        ),
        EFI_SUCCESS
    );
    // The same unsigned write is refused once a PK exists.
    let mut uv = with_pk();
    assert_eq!(sb_state(&mut uv), (0, 1)); // user mode, Secure Boot on
    assert_eq!(
        set(
            &mut uv,
            &EFI_IMAGE_SECURITY_DATABASE,
            "db",
            SB_ATTRS,
            &unsigned
        ),
        EFI_SECURITY_VIOLATION
    );
}

#[test]
fn signed_key_updates() {
    let mut uv = with_pk();
    let kek = include_bytes!("testdata/kek.auth");
    let db = include_bytes!("testdata/db.auth");

    // db can't be set before there's a KEK to sign it.
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", SB_ATTRS, db),
        EFI_SECURITY_VIOLATION
    );
    // KEK signed by PK, then db signed by KEK.
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "KEK", SB_ATTRS, kek),
        EFI_SUCCESS
    );
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", SB_ATTRS, db),
        EFI_SUCCESS
    );
    let stored = get(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db").unwrap();
    assert_eq!(
        siglist::certificates(&stored),
        vec![include_bytes!("testdata/db.der").to_vec()]
    );

    // With signed attributes (as Windows and signing tools often produce).
    let attrs = include_bytes!("testdata/db-attrs.auth");
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", SB_ATTRS, attrs),
        EFI_SUCCESS
    );
    // Signed by a key the KEK certified.
    let chain = include_bytes!("testdata/db-chain.auth");
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", SB_ATTRS, chain),
        EFI_SUCCESS
    );
}

#[test]
fn bad_key_updates_are_refused() {
    let mut uv = with_pk();
    assert_eq!(
        set(
            &mut uv,
            &EFI_GLOBAL_VARIABLE,
            "KEK",
            SB_ATTRS,
            include_bytes!("testdata/kek.auth")
        ),
        EFI_SUCCESS
    );
    let db = include_bytes!("testdata/db.auth");
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", SB_ATTRS, db),
        EFI_SUCCESS
    );
    let before = get(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db").unwrap();

    // Signed by a key nobody trusts.
    let forged = include_bytes!("testdata/db-forged.auth");
    assert_eq!(
        set(
            &mut uv,
            &EFI_IMAGE_SECURITY_DATABASE,
            "db",
            SB_ATTRS,
            forged
        ),
        EFI_SECURITY_VIOLATION
    );
    // A valid update with the content changed after signing.
    let mut tampered = db.to_vec();
    *tampered.last_mut().unwrap() ^= 1;
    assert_eq!(
        set(
            &mut uv,
            &EFI_IMAGE_SECURITY_DATABASE,
            "db",
            SB_ATTRS,
            &tampered
        ),
        EFI_SECURITY_VIOLATION
    );
    // An older (replayed) update.
    let old = include_bytes!("testdata/db-old.auth");
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", SB_ATTRS, old),
        EFI_SECURITY_VIOLATION
    );
    // A valid signature, but for other attributes (not the ones signed).
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", 0x67, db),
        EFI_SECURITY_VIOLATION
    );
    // A plain write of a Secure Boot variable.
    assert_eq!(
        set(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db", 7, &[1, 2, 3]),
        EFI_INVALID_PARAMETER
    );
    // SetupMode can't be written at all.
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "SetupMode", 6, &[1]),
        EFI_WRITE_PROTECTED
    );

    assert_eq!(
        get(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db").unwrap(),
        before
    );
    assert_eq!(sb_state(&mut uv), (0, 1));
}

#[test]
fn append_merges_signature_lists() {
    let mut uv = with_pk();
    set(
        &mut uv,
        &EFI_GLOBAL_VARIABLE,
        "KEK",
        SB_ATTRS,
        include_bytes!("testdata/kek.auth"),
    );
    set(
        &mut uv,
        &EFI_IMAGE_SECURITY_DATABASE,
        "db",
        SB_ATTRS,
        include_bytes!("testdata/db.auth"),
    );
    let append = include_bytes!("testdata/db-append.auth");
    assert_eq!(
        set(
            &mut uv,
            &EFI_IMAGE_SECURITY_DATABASE,
            "db",
            SB_ATTRS | 0x40,
            append
        ),
        EFI_SUCCESS
    );
    let mut s = siglist::SigList::default();
    s.parse(&get(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db").unwrap());
    assert_eq!(s.x509.len(), 1);
    assert_eq!(s.sha256.len(), 1);
}

#[test]
fn locked_variables_after_end_of_dxe() {
    let mut uv = service();
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "Locked", 7, &[1]),
        EFI_SUCCESS
    );
    policy::add(
        &mut uv,
        policy::Policy::lock_now(EFI_GLOBAL_VARIABLE, &ucs2("Locked")),
    );
    // Policies apply from the end of DXE.
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "Locked", 7, &[2]),
        EFI_SUCCESS
    );
    uv.end_of_dxe = true;
    assert_eq!(
        set(&mut uv, &EFI_GLOBAL_VARIABLE, "Locked", 7, &[3]),
        EFI_WRITE_PROTECTED
    );
}

#[test]
fn saved_store_reloads() {
    let mut uv = with_pk();
    set(
        &mut uv,
        &EFI_GLOBAL_VARIABLE,
        "KEK",
        SB_ATTRS,
        include_bytes!("testdata/kek.auth"),
    );
    set(&mut uv, &EFI_GLOBAL_VARIABLE, "BootOrder", 7, &[1, 0]);
    let json = uv.store().to_json();
    let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
    let mut back = UefiVars::new(mem, VariableStore::from_json(&json).unwrap(), None);
    back.buf_size = MAX_BUFFER_SIZE;
    assert_eq!(
        get(&mut back, &EFI_GLOBAL_VARIABLE, "BootOrder"),
        Ok(vec![1, 0])
    );
    assert_eq!(sb_state(&mut back), (0, 1));
    // The KEK's timestamp came back too: replaying it fails.
    let kek_again = include_bytes!("testdata/kek.auth");
    let mut older = kek_again.to_vec();
    older[0] = 0xE0; // year 2016 (and an invalid signature anyway)
    older[1] = 0x07;
    assert_eq!(
        set(&mut back, &EFI_GLOBAL_VARIABLE, "KEK", SB_ATTRS, &older),
        EFI_SECURITY_VIOLATION
    );
}

#[test]
#[ignore] // needs /tmp/sb.json from virt-fw-vars
fn reads_virt_fw_vars_json() {
    let text = std::fs::read_to_string("/tmp/sb.json").unwrap();
    let store = VariableStore::from_json(&text).unwrap();
    let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
    let mut uv = UefiVars::new(mem, store, None);
    uv.buf_size = MAX_BUFFER_SIZE;
    assert_eq!(sb_state(&mut uv), (0, 1));
    let db = get(&mut uv, &EFI_IMAGE_SECURITY_DATABASE, "db").unwrap();
    assert!(siglist::certificates(&db).len() >= 4);
}
