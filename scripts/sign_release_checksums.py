#!/usr/bin/env python3
"""Offline Ed25519 signing and verification for OxideSwarm release SHA256SUMS (`UPD-1`, design 0118, Q109/Q111).

Per Q111 (decided 2026-12-12), release signing is strictly offline on the owner's machine:
no signing key ever lives in GitHub Actions secrets. `.github/workflows/release.yml` publishes
the release archives and `SHA256SUMS` without `.sig`; the owner downloads and verifies
`SHA256SUMS`, signs it offline with `--key-file`, and uploads `SHA256SUMS.sig` with
`gh release upload <tag> SHA256SUMS.sig`.

Uses only the Python standard library and the system `openssl` CLI (OpenSSL 3.x with raw Ed25519
support via `pkeyutl -rawin`), requiring zero third-party packages or network access.

Modes:
  sign                  Sign a SHA256SUMS file into SHA256SUMS.sig (128 lowercase hex chars + LF).
                        Reads the private key strictly from `--key-file` (never from CLI arguments
                        or CI environment variables). When `--verify-source` points to
                        `crates/cli/src/update/verify.rs`, fails closed (exit 21) if
                        `RELEASE_SIGNING_PUBLIC_KEY` is non-zero and does not match the key file.
  verify                Verify a SHA256SUMS.sig file against a public key (`--pubkey-hex` or
                        `--verify-source crates/cli/src/update/verify.rs`).
  --self-test           Run an offline ephemeral-key round-trip + tamper + fail-closed test suite.
  --print-owner-ceremony Print offline owner key-generation instructions (never creates a key).
"""

from __future__ import annotations

import argparse
import base64
import os
import re
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

# RFC 8410 DER prefixes for raw 32-byte Ed25519 keys.
ED25519_PKCS8_PREFIX = bytes.fromhex("302e020100300506032b657004220420")
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")

ZERO_PUBKEY = b"\x00" * 32


def _run_openssl(args: list[str], *, input_bytes: bytes | None = None) -> bytes:
    try:
        proc = subprocess.run(
            ["openssl", *args],
            input=input_bytes,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
    except FileNotFoundError as exc:
        raise RuntimeError(
            "openssl CLI not found on PATH; install OpenSSL 3.x (e.g. `brew install openssl@3` on macOS)"
        ) from exc
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        hint = ""
        if "Algorithm ED25519 not found" in err or "algorithm ED25519 not found" in err or "LibreSSL" in err:
            hint = (
                " (Hint: stock macOS /usr/bin/openssl is LibreSSL and does not support ED25519; "
                "install OpenSSL 3.x via `brew install openssl@3` and put its bin directory first on PATH.)"
            )
        raise RuntimeError(f"openssl {' '.join(args)} failed (rc={proc.returncode}): {err}{hint}")
    return proc.stdout


def parse_compiled_public_key(verify_rs: Path) -> bytes:
    """Extracts the 32-byte `RELEASE_SIGNING_PUBLIC_KEY` constant from verify.rs."""
    src = verify_rs.read_text(encoding="utf-8")
    m_repeat = re.search(
        r"pub\s+const\s+RELEASE_SIGNING_PUBLIC_KEY\s*:\s*\[\s*u8\s*;\s*32\s*\]\s*=\s*\[\s*(0x00|0u8|0)\s*;\s*32\s*\]\s*;",
        src,
    )
    if m_repeat:
        return ZERO_PUBKEY

    m_array = re.search(
        r"pub\s+const\s+RELEASE_SIGNING_PUBLIC_KEY\s*:\s*\[\s*u8\s*;\s*32\s*\]\s*=\s*\[([^\]]+)\]\s*;",
        src,
        re.S,
    )
    if not m_array:
        raise ValueError(f"could not locate RELEASE_SIGNING_PUBLIC_KEY in {verify_rs}")

    body = re.sub(r"//[^\n]*", "", m_array.group(1))
    raw_items = [tok.strip() for tok in body.split(",") if tok.strip()]
    if len(raw_items) != 32:
        raise ValueError(
            f"RELEASE_SIGNING_PUBLIC_KEY in {verify_rs} has {len(raw_items)} elements (expected 32)"
        )
    out = bytearray()
    for tok in raw_items:
        cleaned = tok.removesuffix("u8").replace("_", "").strip()
        val = int(cleaned, 0)
        if not (0 <= val <= 255):
            raise ValueError(f"byte value out of range in {verify_rs}: {tok!r}")
        out.append(val)
    return bytes(out)


def _pem_wrap(label: str, der: bytes) -> bytes:
    b64 = base64.encodebytes(der).decode("ascii")
    return f"-----BEGIN {label}-----\n{b64}-----END {label}-----\n".encode("ascii")


def normalize_private_key_pem(raw_key: str) -> bytes:
    """Accepts PKCS#8 PEM, 64-char hex 32-byte seed, or standard base64 32-byte seed/DER."""
    text = raw_key.strip()
    if not text:
        raise ValueError("private signing key is empty")
    if "-----BEGIN " in text:
        return (text + "\n").encode("utf-8")
    if len(text) == 64 and all(c in "0123456789abcdefABCDEF" for c in text):
        seed = bytes.fromhex(text)
        return _pem_wrap("PRIVATE KEY", ED25519_PKCS8_PREFIX + seed)
    try:
        decoded = base64.b64decode(text, validate=True)
    except Exception as exc:
        raise ValueError(
            "signing key must be PKCS#8 PEM, 64-char hex seed, or standard base64"
        ) from exc
    if len(decoded) == 32:
        return _pem_wrap("PRIVATE KEY", ED25519_PKCS8_PREFIX + decoded)
    if len(decoded) == 48 and decoded.startswith(ED25519_PKCS8_PREFIX):
        return _pem_wrap("PRIVATE KEY", decoded)
    raise ValueError(
        f"unsupported decoded signing key length ({len(decoded)} bytes); expected 32-byte seed or 48-byte PKCS#8 DER"
    )


def public_key_pem_from_raw(pubkey_32: bytes) -> bytes:
    if len(pubkey_32) != 32:
        raise ValueError(f"expected 32-byte ed25519 public key, got {len(pubkey_32)} bytes")
    return _pem_wrap("PUBLIC KEY", ED25519_SPKI_PREFIX + pubkey_32)


def decode_signature_bytes(raw_sig: bytes) -> bytes:
    """Matches `crates/cli/src/update/verify.rs::decode_ed25519_signature`."""
    if len(raw_sig) == 64:
        return raw_sig
    text = raw_sig.decode("utf-8").strip()
    if len(text) == 128 and all(c in "0123456789abcdefABCDEF" for c in text):
        return bytes.fromhex(text)
    decoded = base64.b64decode(text, validate=True)
    if len(decoded) != 64:
        raise ValueError(f"decoded signature must be 64 bytes (got {len(decoded)})")
    return decoded


def sign_bytes_with_pem(sums_bytes: bytes, priv_pem: bytes) -> bytes:
    """Returns the 64-byte raw ed25519 signature over `sums_bytes`."""
    with tempfile.TemporaryDirectory(prefix="ox-sign-") as td:
        td_path = Path(td)
        key_path = td_path / "key.pem"
        msg_path = td_path / "SHA256SUMS"
        sig_path = td_path / "SHA256SUMS.sig.bin"
        _write_private_file(key_path, priv_pem)
        msg_path.write_bytes(sums_bytes)
        _run_openssl(
            [
                "pkeyutl",
                "-sign",
                "-rawin",
                "-inkey",
                str(key_path),
                "-in",
                str(msg_path),
                "-out",
                str(sig_path),
            ]
        )
        sig = sig_path.read_bytes()
        if len(sig) != 64:
            raise RuntimeError(f"openssl produced {len(sig)}-byte signature (expected 64)")
        return sig


def verify_bytes_with_pubkey(sums_bytes: bytes, sig_raw: bytes, pubkey_32: bytes) -> bool:
    """Verifies `sig_raw` against `sums_bytes` and raw 32-byte ed25519 `pubkey_32`."""
    if pubkey_32 == ZERO_PUBKEY:
        raise ValueError("refusing all-zero placeholder RELEASE_SIGNING_PUBLIC_KEY")
    sig_64 = decode_signature_bytes(sig_raw)
    pub_pem = public_key_pem_from_raw(pubkey_32)
    with tempfile.TemporaryDirectory(prefix="ox-verify-") as td:
        td_path = Path(td)
        pub_path = td_path / "pub.pem"
        msg_path = td_path / "SHA256SUMS"
        sig_path = td_path / "SHA256SUMS.sig.bin"
        pub_path.write_bytes(pub_pem)
        msg_path.write_bytes(sums_bytes)
        sig_path.write_bytes(sig_64)
        proc = subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                str(pub_path),
                "-rawin",
                "-in",
                str(msg_path),
                "-sigfile",
                str(sig_path),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        return proc.returncode == 0


def derive_raw_pubkey_from_priv_pem(priv_pem: bytes) -> bytes:
    with tempfile.TemporaryDirectory(prefix="ox-pub-") as td:
        key_path = Path(td) / "key.pem"
        _write_private_file(key_path, priv_pem)
        der = _run_openssl(["pkey", "-in", str(key_path), "-pubout", "-outform", "DER"])
        if len(der) != 44 or not der.startswith(ED25519_SPKI_PREFIX):
            raise RuntimeError(f"unexpected Ed25519 SPKI DER output ({len(der)} bytes)")
        return der[len(ED25519_SPKI_PREFIX) :]


def _write_private_file(path: Path, data: bytes) -> None:
    if os.name == "posix":
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as f:
            f.write(data)
    else:
        path.write_bytes(data)


def _read_key_file_checked(path: Path) -> str:
    if os.name == "posix":
        mode = stat.S_IMODE(path.stat().st_mode)
        if mode & 0o077:
            raise ValueError(
                f"refusing private key file {path} with group/other permissions ({oct(mode)}); chmod 0600 first"
            )
    return path.read_text(encoding="utf-8")


def cmd_sign(args: argparse.Namespace) -> int:
    sums_path = Path(args.sums)
    out_path = Path(args.out)
    if not sums_path.is_file():
        print(f"error: SHA256SUMS file not found: {sums_path}", file=sys.stderr)
        return 1

    compiled_pub: bytes | None = None
    if args.verify_source:
        compiled_pub = parse_compiled_public_key(Path(args.verify_source))

    if not args.key_file:
        print(
            "error: --key-file is required (Q111: signing uses an offline key file on the owner's machine).",
            file=sys.stderr,
        )
        return 21

    key_path = Path(args.key_file)
    if not key_path.is_file():
        print(f"error: private key file not found: {key_path}", file=sys.stderr)
        return 21

    try:
        raw_key = _read_key_file_checked(key_path)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 21

    priv_pem = normalize_private_key_pem(raw_key)
    sums_bytes = sums_path.read_bytes()
    if not sums_bytes.strip():
        print(f"error: refusing to sign empty {sums_path}", file=sys.stderr)
        return 1

    sig_64 = sign_bytes_with_pem(sums_bytes, priv_pem)
    derived_pub = derive_raw_pubkey_from_priv_pem(priv_pem)
    if compiled_pub is not None and compiled_pub != ZERO_PUBKEY:
        if derived_pub != compiled_pub:
            print(
                "error: signing key public key does not match RELEASE_SIGNING_PUBLIC_KEY "
                f"in {args.verify_source}; refusing to ship mismatched SHA256SUMS.sig.",
                file=sys.stderr,
            )
            return 21
        if not verify_bytes_with_pubkey(sums_bytes, sig_64, compiled_pub):
            print("error: self-verification of SHA256SUMS.sig failed!", file=sys.stderr)
            return 21
    elif compiled_pub is not None and compiled_pub == ZERO_PUBKEY:
        print(
            f"warning: {args.verify_source} still holds the [0u8; 32] placeholder "
            "RELEASE_SIGNING_PUBLIC_KEY while a signing key was supplied; binaries built from "
            "this tree will still reject self-updates until the real 32-byte public key is "
            "compiled into verify.rs.",
            file=sys.stderr,
        )
        if not verify_bytes_with_pubkey(sums_bytes, sig_64, derived_pub):
            print("error: self-verification against derived public key failed!", file=sys.stderr)
            return 21
    elif not verify_bytes_with_pubkey(sums_bytes, sig_64, derived_pub):
        print("error: self-verification against derived public key failed!", file=sys.stderr)
        return 21

    out_path.write_text(sig_64.hex() + "\n", encoding="utf-8", newline="\n")
    print(
        f"OK: signed {sums_path.name} -> {out_path.name} "
        f"(pubkey_fp={derived_pub.hex()[:12]}, sig_len=64B/128hex)"
    )
    return 0


def cmd_verify(args: argparse.Namespace) -> int:
    sums_bytes = Path(args.sums).read_bytes()
    sig_raw = Path(args.sig).read_bytes()
    if args.pubkey_hex:
        pub = bytes.fromhex(args.pubkey_hex.strip())
    elif args.verify_source:
        pub = parse_compiled_public_key(Path(args.verify_source))
    else:
        print("error: pass --pubkey-hex or --verify-source", file=sys.stderr)
        return 2
    try:
        ok = verify_bytes_with_pubkey(sums_bytes, sig_raw, pub)
    except ValueError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 21
    if not ok:
        print("FAIL: SHA256SUMS.sig verification failed", file=sys.stderr)
        return 21
    print(f"OK: verified {args.sig} against pubkey_fp={pub.hex()[:12]}")
    return 0


def run_self_test() -> int:
    with tempfile.TemporaryDirectory(prefix="ox-sign-selftest-") as td:
        td_path = Path(td)
        priv_a = td_path / "ephemeral_a.pem"
        priv_b = td_path / "ephemeral_b.pem"
        _run_openssl(["genpkey", "-algorithm", "ED25519", "-out", str(priv_a)])
        _run_openssl(["genpkey", "-algorithm", "ED25519", "-out", str(priv_b)])
        if os.name == "posix":
            os.chmod(priv_a, 0o600)
            os.chmod(priv_b, 0o600)
        pem_a = priv_a.read_bytes()
        pem_b = priv_b.read_bytes()
        pub_a = derive_raw_pubkey_from_priv_pem(pem_a)
        pub_b = derive_raw_pubkey_from_priv_pem(pem_b)

        sums_path = td_path / "SHA256SUMS"
        sig_path = td_path / "SHA256SUMS.sig"
        sums_bytes = (
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  "
            b"oxideswarm-0.4.9-x86_64-unknown-linux-gnu.tar.gz\n"
        )
        sums_path.write_bytes(sums_bytes)

        # 1. Sign with PEM and verify hex + raw + tamper detection.
        sig_64 = sign_bytes_with_pem(sums_bytes, pem_a)
        sig_path.write_text(sig_64.hex() + "\n", encoding="utf-8", newline="\n")
        assert verify_bytes_with_pubkey(sums_bytes, sig_path.read_bytes(), pub_a)
        assert not verify_bytes_with_pubkey(sums_bytes + b"tamper", sig_path.read_bytes(), pub_a)
        tampered_sig = bytes([sig_64[0] ^ 0xFF]) + sig_64[1:]
        assert not verify_bytes_with_pubkey(sums_bytes, tampered_sig, pub_a)
        assert not verify_bytes_with_pubkey(sums_bytes, sig_64, pub_b)

        # 2. Verify verify.rs parser for both [0u8; 32] placeholder and explicit 32-byte key.
        placeholder_rs = td_path / "verify_zero.rs"
        placeholder_rs.write_text(
            "pub const RELEASE_SIGNING_PUBLIC_KEY: [u8; 32] = [0u8; 32];\n",
            encoding="utf-8",
        )
        assert parse_compiled_public_key(placeholder_rs) == ZERO_PUBKEY

        configured_rs = td_path / "verify_real.rs"
        arr_literal = ", ".join(f"0x{b:02x}" for b in pub_a)
        configured_rs.write_text(
            f"pub const RELEASE_SIGNING_PUBLIC_KEY: [u8; 32] = [\n"
            f"    // inline comment inside key literal\n"
            f"    {arr_literal},\n"
            f"];\n",
            encoding="utf-8",
        )
        assert parse_compiled_public_key(configured_rs) == pub_a

        # 3. Missing --key-file or nonexistent key path must fail closed (exit 21).
        rc_no_key = cmd_sign(
            argparse.Namespace(
                sums=str(sums_path),
                out=str(td_path / "no_key.sig"),
                key_file=None,
                verify_source=str(configured_rs),
            )
        )
        assert rc_no_key == 21 and not (td_path / "no_key.sig").exists()

        rc_missing_key = cmd_sign(
            argparse.Namespace(
                sums=str(sums_path),
                out=str(td_path / "missing_key.sig"),
                key_file=str(td_path / "does_not_exist.pem"),
                verify_source=str(configured_rs),
            )
        )
        assert rc_missing_key == 21 and not (td_path / "missing_key.sig").exists()

        # 4. On POSIX, a group/other-readable key file must be refused (exit 21).
        if os.name == "posix":
            loose_key = td_path / "loose.pem"
            loose_key.write_bytes(pem_a)
            os.chmod(loose_key, 0o644)
            rc_loose = cmd_sign(
                argparse.Namespace(
                    sums=str(sums_path),
                    out=str(td_path / "loose.sig"),
                    key_file=str(loose_key),
                    verify_source=str(configured_rs),
                )
            )
            assert rc_loose == 21 and not (td_path / "loose.sig").exists()

        # 5. Mismatched --key-file B against compiled pubkey A must fail closed (exit 21).
        rc_mismatch = cmd_sign(
            argparse.Namespace(
                sums=str(sums_path),
                out=str(td_path / "mismatch.sig"),
                key_file=str(priv_b),
                verify_source=str(configured_rs),
            )
        )
        assert rc_mismatch == 21 and not (td_path / "mismatch.sig").exists()

        # 6. Matching --key-file A succeeds and verifies via cmd_verify (both --verify-source & --pubkey-hex).
        ok_sig = td_path / "ok.sig"
        rc_ok = cmd_sign(
            argparse.Namespace(
                sums=str(sums_path),
                out=str(ok_sig),
                key_file=str(priv_a),
                verify_source=str(configured_rs),
            )
        )
        assert rc_ok == 0 and ok_sig.is_file()
        assert (
            cmd_verify(
                argparse.Namespace(
                    sums=str(sums_path),
                    sig=str(ok_sig),
                    pubkey_hex=None,
                    verify_source=str(configured_rs),
                )
            )
            == 0
        )
        assert (
            cmd_verify(
                argparse.Namespace(
                    sums=str(sums_path),
                    sig=str(ok_sig),
                    pubkey_hex=pub_a.hex(),
                    verify_source=None,
                )
            )
            == 0
        )
        # Verify against [0u8; 32] placeholder must fail closed (exit 21).
        assert (
            cmd_verify(
                argparse.Namespace(
                    sums=str(sums_path),
                    sig=str(ok_sig),
                    pubkey_hex=None,
                    verify_source=str(placeholder_rs),
                )
            )
            == 21
        )

    print("SELF-TEST PASS: offline --key-file sign, verify, tamper detection, mode check, and fail-closed mismatch all verified.")
    return 0


def print_owner_ceremony() -> int:
    print(
        """Owner Offline Release Signing Key Ceremony (Q109 / Q111, design 0118)
--------------------------------------------------------------------
Per Q111 (decided 2026-12-12), signing is strictly offline on the owner's machine.
No release signing private key is ever stored in GitHub Actions secrets.

1. Generate an Ed25519 release signing key offline (never commit or upload the private key):
     umask 077
     openssl genpkey -algorithm ED25519 -out oxideswarm-release-ed25519.pem

   Note: stock macOS `/usr/bin/openssl` is LibreSSL (no `ED25519` support); on macOS install
   OpenSSL 3.x (e.g. `brew install openssl@3` and put its `bin` first on `PATH`).

2. Extract the 32-byte verifying public key as a Rust `[u8; 32]` array and commit it in
   `crates/cli/src/update/verify.rs` (`RELEASE_SIGNING_PUBLIC_KEY`) via a `[C]` PR:
     openssl pkey -in oxideswarm-release-ed25519.pem -pubout -outform DER | tail -c 32 | od -An -tx1

3. After `.github/workflows/release.yml` publishes `v<X.Y.Z>` (8 archives + `SHA256SUMS`),
   download and verify `SHA256SUMS` + `gh attestation verify` on every archive, then sign offline:
     python3 scripts/sign_release_checksums.py sign \\
       --sums SHA256SUMS --out SHA256SUMS.sig \\
       --key-file oxideswarm-release-ed25519.pem \\
       --verify-source crates/cli/src/update/verify.rs
     python3 scripts/sign_release_checksums.py verify \\
       --sums SHA256SUMS --sig SHA256SUMS.sig \\
       --verify-source crates/cli/src/update/verify.rs
     gh release upload v<X.Y.Z> SHA256SUMS.sig --repo DuongNAD/OxideSwarm

See `docs/guides/cut-a-release.md` for full offline verification (including the 0.4.9 client
check and the one-time manual upgrade step for existing 0.4.9 users).
"""
    )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Offline Ed25519 signing and verification for OxideSwarm SHA256SUMS")
    parser.add_argument("--self-test", action="store_true", help="Run offline ephemeral-key self-tests")
    parser.add_argument(
        "--print-owner-ceremony",
        action="store_true",
        help="Print offline owner key-generation instructions (does not generate a key)",
    )
    sub = parser.add_subparsers(dest="cmd")

    p_sign = sub.add_parser("sign", help="Sign SHA256SUMS into SHA256SUMS.sig offline using --key-file")
    p_sign.add_argument("--sums", required=True, help="Path to SHA256SUMS")
    p_sign.add_argument("--out", required=True, help="Output path for SHA256SUMS.sig")
    p_sign.add_argument(
        "--key-file",
        required=True,
        help="Path to offline Ed25519 private key file (mode 0600 on Unix; never stored in CI)",
    )
    p_sign.add_argument(
        "--verify-source",
        default=None,
        help="Path to crates/cli/src/update/verify.rs to cross-check RELEASE_SIGNING_PUBLIC_KEY",
    )

    p_ver = sub.add_parser("verify", help="Verify SHA256SUMS.sig")
    p_ver.add_argument("--sums", required=True, help="Path to SHA256SUMS")
    p_ver.add_argument("--sig", required=True, help="Path to SHA256SUMS.sig")
    p_ver.add_argument("--pubkey-hex", default=None, help="64-char hex Ed25519 public key")
    p_ver.add_argument(
        "--verify-source",
        default=None,
        help="Path to crates/cli/src/update/verify.rs",
    )

    args = parser.parse_args()
    try:
        if args.self_test:
            return run_self_test()
        if args.print_owner_ceremony:
            return print_owner_ceremony()
        if args.cmd == "sign":
            return cmd_sign(args)
        if args.cmd == "verify":
            return cmd_verify(args)
    except RuntimeError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    parser.print_help()
    return 2


if __name__ == "__main__":
    sys.exit(main())
