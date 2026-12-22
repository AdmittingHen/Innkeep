#!/usr/bin/env python3
"""Makes test data for Innkeep's UEFI variable service: a Secure Boot key
set (PK, KEK, db) and authenticated variable updates signed with openssl,
including updates that must be refused (wrong signer, replayed).

    make-test-data.py <output-dir>

Files: *.der certificates, and *.auth payloads (EFI_VARIABLE_AUTHENTICATION_2
followed by the new data) for:
  kek.auth          KEK  = [kek cert]      signed by PK   (2025-01-01)
  db.auth           db   = [db cert]       signed by KEK  (2025-01-02)
  db-attrs.auth     db   = [db cert]       signed by KEK, with signed attributes (2025-01-03)
  db-forged.auth    db   = [db cert]       signed by an unrelated key (2025-01-04)
  db-old.auth       db   = [db cert]       signed by KEK, older timestamp (2024-12-31)
  db-append.auth    db  += [sha256 hash]   signed by KEK, append write (2025-01-05)
  db-chain.auth     db   = [db cert]       signed by a key the KEK certified (2025-01-06)
"""
import os
import struct
import subprocess
import sys
import tempfile
import uuid

OUT = sys.argv[1]
os.makedirs(OUT, exist_ok=True)
T = tempfile.mkdtemp()

GLOBAL = uuid.UUID("8be4df61-93ca-11d2-aa0d-00e098032b8c")
IMAGE_DB = uuid.UUID("d719b2cb-3d3a-4596-a3bc-dad00e67656f")
X509 = uuid.UUID("a5c059a1-94e4-4aa7-87b5-ab155c2bf072")
SHA256 = uuid.UUID("c1c41626-504c-4092-aca9-41f936934328")
PKCS7 = uuid.UUID("4aafd29d-68df-49ee-8aa9-347d375665a7")
OWNER = uuid.UUID("11111111-2222-3333-4444-555555555555")
ATTRS = 0x27  # NV | BS | RT | TIME_BASED_AUTH
APPEND = 0x40


def run(*args):
    subprocess.run(args, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def path(name):
    return os.path.join(T, name)


def selfsigned(name, cn, ca=True):
    ext = "basicConstraints=critical,CA:TRUE" if ca else "basicConstraints=CA:FALSE"
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256", "-days", "3650",
        "-subj", f"/CN={cn}", "-keyout", path(name + ".key"), "-out", path(name + ".pem"),
        "-addext", ext)


def issued(name, cn, issuer, ca=False):
    run("openssl", "req", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={cn}",
        "-keyout", path(name + ".key"), "-out", path(name + ".csr"))
    with open(path(name + ".ext"), "w") as f:
        f.write("basicConstraints=critical,CA:TRUE\n" if ca else "basicConstraints=CA:FALSE\n")
    run("openssl", "x509", "-req", "-in", path(name + ".csr"), "-CA", path(issuer + ".pem"),
        "-CAkey", path(issuer + ".key"), "-CAcreateserial", "-days", "3650", "-sha256",
        "-extfile", path(name + ".ext"), "-out", path(name + ".pem"))


def der(name):
    run("openssl", "x509", "-in", path(name + ".pem"), "-outform", "DER", "-out", path(name + ".der"))
    return open(path(name + ".der"), "rb").read()


def siglist_x509(cert):
    sig = OWNER.bytes_le + cert
    return X509.bytes_le + struct.pack("<III", 28 + len(sig), 0, len(sig)) + sig


def siglist_sha256(h):
    sig = OWNER.bytes_le + h
    return SHA256.bytes_le + struct.pack("<III", 28 + len(sig), 0, len(sig)) + sig


def efi_time(y, mo, d):
    return struct.pack("<HBBBBBBIhBB", y, mo, d, 0, 0, 0, 0, 0, 0, 0, 0)


def auth2(name, guid, attrs, time, data, signer, chain=(), attributes=False):
    tbs = name.encode("utf-16-le") + guid.bytes_le + struct.pack("<I", attrs) + time + data
    open(path("tbs"), "wb").write(tbs)
    cmd = ["openssl", "cms", "-sign", "-binary", "-in", path("tbs"), "-signer", path(signer + ".pem"),
           "-inkey", path(signer + ".key"), "-outform", "DER", "-out", path("sig"), "-md", "sha256"]
    if not attributes:
        cmd.append("-noattr")
    for c in chain:
        cmd += ["-certfile", path(c + ".pem")]
    run(*cmd)
    sig = open(path("sig"), "rb").read()
    # WIN_CERTIFICATE_UEFI_GUID: length, revision 0x0200, type EFI_GUID, PKCS7 GUID, data.
    wincert = struct.pack("<IHH", 24 + len(sig), 0x0200, 0x0EF1) + PKCS7.bytes_le + sig
    return time + wincert + data


selfsigned("pk", "Innkeep Test PK")
selfsigned("kek", "Innkeep Test KEK")
selfsigned("db", "Innkeep Test DB", ca=False)
selfsigned("other", "Not The KEK")
issued("kekchild", "Signer certified by KEK", "kek")
for n in ("pk", "kek", "db", "other"):
    open(os.path.join(OUT, n + ".der"), "wb").write(der(n))

kek = siglist_x509(der("kek"))
db = siglist_x509(der("db"))
pk = siglist_x509(der("pk"))
open(os.path.join(OUT, "pk.esl"), "wb").write(pk)

files = {
    "kek.auth": auth2("KEK", GLOBAL, ATTRS, efi_time(2025, 1, 1), kek, "pk"),
    "db.auth": auth2("db", IMAGE_DB, ATTRS, efi_time(2025, 1, 2), db, "kek"),
    "db-attrs.auth": auth2("db", IMAGE_DB, ATTRS, efi_time(2025, 1, 3), db, "kek", attributes=True),
    "db-forged.auth": auth2("db", IMAGE_DB, ATTRS, efi_time(2025, 1, 4), db, "other"),
    "db-old.auth": auth2("db", IMAGE_DB, ATTRS, efi_time(2024, 12, 31), db, "kek"),
    "db-append.auth": auth2("db", IMAGE_DB, ATTRS | APPEND, efi_time(2025, 1, 5),
                            siglist_sha256(bytes(range(32))), "kek"),
    "db-chain.auth": auth2("db", IMAGE_DB, ATTRS, efi_time(2025, 1, 6), db, "kekchild"),
}
for name, data in files.items():
    open(os.path.join(OUT, name), "wb").write(data)
print("wrote", len(files) + 5, "files to", OUT)
