# Security

This chapter documents the security surface as the code actually implements it:
the stated threat model, authentication, password hashing, TLS 1.3 and X.509
validation, ACL/RLS enforcement points, the admin API, secrets handling, the
cryptographic inventory, the unsafe boundary, and the security test matrix.

Sources are `SECURITY.md`, `docs/adr/0006-security-baseline.md`,
`rusty_crypto`, `rusty_tls`, `rusty_sys`, `rusty_server`, `rusty_catalog`,
the `pgadmin_server` crate and the test suites.

## 1. Threat model

`SECURITY.md` declares in scope: SQL injection, authentication bypass,
privilege escalation, memory safety, denial of service through resource
exhaustion, path traversal, credential leakage, protocol smuggling, and unsafe
deserialization of pages, WAL, protocol frames or columnar parts.

Out of scope: vulnerabilities requiring a compromised host account, physical
access, or an already-trusted superuser; and missing features that are
documented as unsupported.

Supported versions: only current `main`; the project is pre-release.

`docs/adr/0006-security-baseline.md` records the intended baseline:

- SCRAM-SHA-256 by default (channel binding once TLS exists), MD5 disabled
  unless explicitly enabled, `trust` only on the local Unix socket;
- bind to localhost/Unix by default; non-local connections require TLS 1.3
  implemented in-house;
- PostgreSQL-compatible roles, ACLs and RLS, “checked in the executor, not in
  the UI layer”;
- `#![forbid(unsafe_code)]` everywhere except `rusty_sys`; secrets zeroized and
  compared in constant time; lengths validated before allocation;
- pgAdmin talks to servers only through the parameterized wire protocol;
- admin UI on localhost with HttpOnly/SameSite cookies, CSRF tokens, CSP, no
  `eval`, credentials encrypted at rest;
- verification through fuzzing, differential tests, crash injection and Kani.

## 2. Baseline claims versus what is enforced

| Claim | Status in the code |
|---|---|
| Memory-safe Rust, `unsafe` only in `rusty_sys` | Enforced: every other crate forbids unsafe; see §10 |
| Zero third-party runtime crates | Enforced: `rusty_crypto`, `rusty_sys` have empty dependency lists; `pgadmin_server` depends only on in-tree crates |
| SCRAM-SHA-256 by default | Enforced for TCP: `trust` for Unix/loopback without HBA rules, `scram-sha-256` otherwise (`rusty_server/src/auth.rs:AuthConfig::method`) |
| Remote connections require TLS | Enforced: non-loopback TCP without TLS is refused with `28000` (`rusty_server/src/session.rs`) |
| Roles, ACLs and RLS | Partially: the ACL model exists in `rusty_catalog`; **no executor call sites**; RLS is parsed and dumped but not enforced (§6) |
| Secrets zeroized and constant-time compared | Partially: `ct_eq` is used widely; zeroization is best effort and incomplete (§8) |
| Lengths validated before allocation | Enforced across pgwire, HTTP, WAL, pages and columnar parts |
| Malformed input never panics | Enforced by design in decoders; release profile uses `panic = "abort"` |
| Channel binding | **Not implemented** |
| Kani proofs | **None exist** |

`SECURITY.md` still says “Until TLS is available, bind to loopback...” even
though TLS exists, and claims ACL/RLS compatibility that the executor does not
implement.

## 3. Authentication

### 3.1 SCRAM-SHA-256

Implemented in `rusty_crypto/src/scram.rs` (RFC 5802/7677).

Verifier format:

```
SCRAM-SHA-256$<iterations>:<salt-b64>$<stored-key-b64>:<server-key-b64>
```

Key derivation (`scram_sha256_keys`):

```
SaltedPassword = PBKDF2-HMAC-SHA-256(prepared_password, salt, iterations, 32)
ClientKey      = HMAC(SaltedPassword, "Client Key")
StoredKey      = SHA-256(ClientKey)
ServerKey      = HMAC(SaltedPassword, "Server Key")
```

Iterations are bounded by `MIN_ITERATIONS = 1` and
`MAX_ITERATIONS = 1_000_000` on both verifier creation and parsing.

Client proof: `ClientSignature = HMAC(StoredKey, AuthMessage)`,
`Proof = ClientKey XOR ClientSignature`. The server reconstructs
`ClientKey = Proof XOR ClientSignature`, hashes it and compares with `ct_eq`
against `StoredKey`. The server proof is
`HMAC(ServerKey, AuthMessage)`, checked by the client with `ct_eq`.

Nonces must be printable ASCII `0x21..=0x7e` without commas; the server nonce
must strictly extend the client nonce.

**Channel binding is not implemented**: `ScramServer::handle_client_first`
rejects a `p=` GS2 flag (“SCRAM channel binding is not supported”), only `n`/`y`
are accepted, and `compute_client` always sends `c=biws` (base64 of `n,,`).

SASLprep is a subset: non-ASCII spaces are mapped, RFC 3454 B.1 characters are
dropped, ASCII controls and other non-ASCII characters are rejected (no NFKC).
`prepared_password` falls back to the raw password, matching libpq.

### 3.2 Server integration

`AuthMethod::{Trust, ScramSha256, Password, Md5}` is chosen by the first
matching HBA rule (`rusty_server/src/auth.rs`).

- Unknown users get a dummy verifier
  (`scram_sha256_verifier("invalid-password", b"rusty-dummy-salt", 4096)`) so
  the exchange runs before failing with `28P01`.
- The cleartext method verifies a supplied password against a SCRAM verifier by
  re-deriving keys and constant-time comparing `stored_key`.
- MD5 uses a 4-byte random salt against a legacy `md5<32 hex>` verifier,
  responding `md5(hex(md5(password + user)) + salt)`, compared with `ct_eq`.
  It is reachable only through an explicit `md5` HBA line.
- `initdb` generates the SCRAM verifier with `SCRAM_ITERATIONS = 4096`
  (`rusty_initdb/src/scram.rs`) and writes
  `password_encryption = scram-sha-256`.

There are **three independent SCRAM/verifier implementations**
(`rusty_crypto`, `rusty_client/src/crypto/scram.rs`,
`rusty_initdb/src/scram.rs`), plus the client's own MD5/SHA-256/HMAC/PBKDF2.
That triples the audit surface.

### 3.3 Admin password hashing

The admin server uses Argon2id, not PostgreSQL roles
(`rusty_crypto/src/argon2.rs`). Defaults in
`pgadmin_server/src/users.rs`: 19,456 KiB memory, 2 iterations, parallelism 1,
32-byte output, 16-byte random salt. Argon2 caps: 1 GiB memory, 2^20 passes,
1024 lanes, salt 8-64 bytes, tag 4-1024 bytes.

## 4. TLS

`rusty_tls` implements **TLS 1.3 only** (RFC 8446); `TLS13_VERSION = 0x0304` and
both sides require it in `supported_versions`. There is no TLS 1.2 path.

### 4.1 Cipher suites and key exchange

```
TLS_CHACHA20_POLY1305_SHA256  0x1303   default
TLS_AES_128_GCM_SHA256        0x1301
TLS_AES_256_GCM_SHA384        0x1302
```

`select_cipher_suite` prefers ChaCha20-Poly1305, then AES-128-GCM, then
AES-256-GCM; no common suite is alert 40.

Key exchange is only `x25519` (`X25519_GROUP = 0x001d`), implemented as an
RFC 7748 Montgomery ladder with branch-free conditional swaps and clamping; an
all-zero shared secret is rejected. Other key shares are rejected, and
HelloRetryRequest is supported when the initial key share is absent.

### 4.2 Signatures and certificates

Only `ed25519` (`0x0807`) and `ecdsa_secp256r1_sha256` (`0x0403`) are supported.
There is no RSA. CertificateVerify always uses SHA-256 for these schemes.

X.509 parsing (`rusty_crypto/src/x509.rs`) extracts version, serial,
signature-algorithm OID, issuer/subject RDNs, validity, DNS/IP SANs, key
algorithm (`Ed25519`, `EcdsaP256`, `Other`), public key, signature and the
TBS bytes.

Validation (`rusty_tls/src/certificate.rs`):

- chain building matches `subject == issuer` (no AKI/SKI), depth capped at
  `MAX_CHAIN_DEPTH = 8`, trust anchor matched by subject plus public key;
- validity window checked for the leaf and every issuer;
- CA basicConstraints and pathLen, keyUsage, EKU serverAuth/clientAuth;
- critical-extension allowlist;
- name constraints for DNS and IP;
- SAN hostname match (no CN fallback), wildcard only as a leading `*.`
  matching one label;
- optional CRL serial check.

**The CRL signature is not verified** and OCSP is not implemented. The
non-test entry points are `verify_server_certificate_with_crl` and
`verify_client_certificate_with_crl`; the plain wrappers are `#[cfg(test)]`.

Private keys must be unencrypted PKCS#8 DER: Ed25519 32-byte seed or P-256
32-byte scalar. There is no encrypted PKCS#8, no RSA, no PKCS#1/SEC1.

### 4.3 Key schedule and record layer

`KeySchedule` (`rusty_tls/src/keyschedule.rs`) implements HKDF-Extract/Expand
with the suite hash, producing `early_secret`, `handshake_secret` and
`master_secret`, plus `derive_secret` and `hkdf_expand_label` (with the
`tls13 ` prefix). `TrafficSecret` derives `key`, `iv`, `finished` and `next`
(`traffic upd`). Finished data is checked with `ct_eq`.

Record layer (`rusty_tls/src/record.rs`):

```
MAX_PLAINTEXT_LEN  = 1 << 14
MAX_CIPHERTEXT_LEN = 2^14 + 256
TAG_LEN            = 16
nonce              = IV XOR 64-bit sequence number
```

Sequence number `u64::MAX` is refused. Inner plaintext padding is stripped.
`change_cipher_spec` must not be encrypted; the outer type must be
`application_data` (23) and the legacy version `0x0303`. Replay and reordering
fail because the sequence number is part of the nonce.

### 4.4 Resumption and downgrade protection

The server issues `NewSessionTicket` (lifetime 86,400 s, `max_early_data = 0`).
The PSK is `HKDF-Expand-Label(resumption_master_secret, "resumption",
ticket_nonce)`. `MemorySessionCache` is a mutexed `HashMap`. The client offers
one PSK identity with `obfuscated_ticket_age = 0`; the server verifies the
binder with `ct_eq`. `PskMode::{PskDheKe, PskKe}` are supported; `psk_ke` omits
(EC)DHE and therefore forward secrecy. HelloRetryRequest discards the PSK.

Downgrade protection: the server forces its random tail away from
`DOWNGRD\x01`, and the client rejects a ServerHello carrying it (alert 70);
legacy version must be `0x0303`.

Not supported: TLS 1.2/1.1/1.0, RSA/RSASSA-PSS, other groups (P-256 ECDHE,
X448, FFDHE), 0-RTT/early data, OCSP, CRL signatures, certificate generation,
encrypted private keys, external PSKs, ticket encryption keys (tickets are
opaque keys into an in-memory map), and ticket-age validation.

## 5. ACLs and RLS

### 5.1 ACL model

`rusty_catalog/src/acl.rs`:

- 13 privileges with PostgreSQL `aclitem` letters
  `r a w d D x t X U C c T m`;
- `PUBLIC = Oid::INVALID`;
- text form `grantee=letters/grantor`.

`Catalog::has_privilege` resolves owner/ACL for `pg_class`, `pg_attribute`,
`pg_namespace`, `pg_database` and `pg_proc`, expands role membership, honours
`PUBLIC`, and passes owners and superusers.

`Catalog::check_access` is weaker: it passes only superuser or owner and
otherwise denies, **without consulting the ACL**.

**Neither is called by the executor.** A repository-wide search finds
`check_access(` and `has_privilege(` only in `rusty_catalog` definitions and
its tests; `rusty_exec` contains no privilege check. ADR-0006's
executor-enforcement claim is not realized in this tree.

Role membership rejects cycles (`Catalog::grant_role`, `role_reaches`) and
honours `rolinherit` (`collect_roles`).

### 5.2 Row-level security

SQL support exists only in the front end and tools:
`rusty_sql/src/parser.rs:parse_create_policy`,
`rusty_sql/src/ast.rs:CreatePolicyStmt`, `rusty_sql/src/deparse.rs`, and
`pg_policy` is referenced by `rusty_dump`. `pg_authid` has `rolbypassrls`.
No row-security enforcement exists in `rusty_exec` or `rusty_planner`.

## 6. Admin API

The admin server lives under `pgadmin/` (`pgadmin_server`).

### 6.1 HTTP hardening

The HTTP/1.0-1.1 parser is hand-written with pre-allocation limits:

```
MAX_REQUEST_LINE 8 KiB     MAX_HEADERS 64
MAX_HEADER_BYTES 64 KiB    MAX_BODY 1 MiB
MAX_UPLOAD_BODY 512 MiB
```

It rejects obs-fold, control bytes in header values, NUL in the path, `..`
path segments, fragments, non-origin-form targets, invalid UTF-8, duplicate
conflicting `Content-Length`, and any `Transfer-Encoding` (501) -- including
`TE` plus `CL` together, which is request smuggling
(`pgadmin_server/src/http.rs:read_request_with_limit`). Percent decoding is
strict UTF-8. The router supports `:param` segments, returns `405` with
`Allow` and `404` for unknown routes.

Middleware order is `RequestId`, `SecurityHeaders`, `SessionMiddleware`,
`Authorization`, `Csrf`. Handler panics are caught with `catch_unwind`, but the
release profile sets `panic = "abort"`, so that isolation does not hold in
release builds.

### 6.2 Authorization

`required_access(method, path)` maps to
`Access::{Public, Authenticated, Operator, Admin, PasswordSelfOrAdmin}`
(`pgadmin_server/src/authorization.rs`):

```
POST /api/session              public
GET/DELETE /api/session         authenticated
/api/health /api/ready /api/status   public
/metrics                       authenticated
/api/users/*                   admin (except POST /api/users/:id/password)
/api/audit                     admin
/api/query                     operator
/api/jobs                      authenticated
/api/servers  GET              authenticated
/api/servers  mutations        operator
/api/servers/:id/restore*      admin
```

`Role::allows` is rank-based (`Viewer 0 < Operator 1 < Admin 2`), so an
Operator requirement also admits Admin. Handlers add object-level checks:
profile owner or admin for profile-scoped operations; job listing/get/cancel
pass `(user_id, is_admin)`; password change requires self or admin; and
last-admin protection applies to delete, demote and disable.

### 6.3 Sessions, CSRF and CSP

- Cookie `pgadmin_session=<64 hex>` with
  `HttpOnly; SameSite=Strict; Path=/`; `Secure` only when TLS is enabled.
- Defaults: 30-minute TTL, 15-minute idle timeout; both enforced and idle
  refreshed in `SessionStore::get`.
- Session and CSRF tokens are 32 random bytes.
- A session is valid only while its user exists, is enabled and matches
  `session_generation`.
- CSRF: every mutation except `POST /api/session` requires `X-CSRF-Token`
  equal to the session token via `ct_eq`. There is no Origin/Referer check and
  no double-submit cookie; SameSite=Strict is the second layer.
- CSP: embedded UI `default-src 'self'`; Angular UI
  `style-src 'self' 'unsafe-inline'` (no script `unsafe-inline`/`eval`),
  `object-src 'none'`, `base-uri 'self'`, `form-action 'self'`,
  `frame-ancestors 'none'`. Also `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY`; HSTS only with TLS.

### 6.4 Query console and injection

The admin server does not build SQL from profile fields. `/api/query`
forwards operator-supplied SQL verbatim through `rusty_client`'s wire
protocol (`pgadmin_server/src/connector.rs:run_query` uses `simple_query`).
For read-only profiles, `readonly::is_read_only` conservatively rejects
non-read statements, but its own docs say it “is not a security boundary”.
ADR-0006's “parameterized wire protocol” applies to pgAdmin's own catalog
queries; the query console is intentionally arbitrary SQL gated by role and
profile ownership.

Other controls: login rate limiting of 5 failures per 60 s keyed by IP and
lowercased username with `Retry-After`; a bounded failed-login audit (1024
entries, no passwords); timing equalization for unknown users via
`dummy_hash`; a bounded metadata-only audit trail; profile-ownership
filtering.

## 7. Secrets

Where secrets live:

- **Database credentials**: SCRAM verifiers in the catalog snapshot; legacy
  MD5 verifiers; plaintext is never stored.
- **Admin user passwords**: Argon2id encodings in `pgadmin-users.json`; `Debug`
  redacts hashes/passwords and API JSON omits them.
- **Profile passwords**: sealed with ChaCha20-Poly1305 under
  PBKDF2-HMAC-SHA256 (100,000 iterations) → HKDF-SHA256. Envelope:
  `[version=1][salt 16][nonce 12][ciphertext||tag]`, AAD
  `b"pgadmin/profile-password/v1"`, HKDF info
  `b"pgadmin/profile-password/aead/v1"`. The operator secret comes from
  `PGADMIN_SECRET`, else a per-process random secret. `AeadCipher` zeroizes its
  secret on Drop and redacts it in `Debug`.
- **Session/CSRF tokens**: 32 random bytes from `/dev/urandom`; the non-Unix
  fallback is a time/address/xorshift mix explicitly documented as not
  cryptographically secure.
- **Key files**: `initdb` uses directory mode `0o700` and file mode `0o600`;
  admin stores write with mode `0o600` and atomic rename plus directory fsync.
  TLS certificate and key files are read as text with no permission check.

Constant-time comparison (`rusty_crypto/src/ct.rs:ct_eq`) accumulates XOR over
equal-length slices and returns early only on a length mismatch. It is used for
SCRAM proofs and server signatures, Argon2 verification, AEAD/GCM tags, TLS
Finished and PSK binders, MD5 responses and the cleartext SCRAM check.

Zeroization (`rusty_crypto/src/zeroize.rs`) is `fill(0)` plus `black_box`,
documented as best effort. It is applied to the XChaCha subkey and the admin
profile-cipher key/secret, but **not** to SCRAM passwords or keys,
`ChaCha20Poly1305::key`, AES round keys, Argon2 memory or TLS traffic secrets.

Leakage through `Debug`: `CertificateKey` includes the private key bytes,
`Session` includes the PSK, and `ScramKeys` includes salt and keys.

## 8. Cryptographic inventory

All primitives are implemented in-tree in `rusty_crypto` (X25519 in
`rusty_tls`):

| Category | Primitives |
|---|---|
| Hashes | SHA-256, SHA-512, SHA-384, SHA-512/256, SHA-512/224, MD5, BLAKE2b (1-64 B output) |
| MAC | HMAC-SHA-256/384/512, Poly1305 |
| KDF | PBKDF2-HMAC-SHA-256, HKDF-SHA-256/384/512 |
| Stream | ChaCha20 (RFC 8439), HChaCha20 |
| AEAD | ChaCha20-Poly1305, XChaCha20-Poly1305, AES-GCM-128/256 (tags 12-16 B) |
| Block | AES-128/192/256 (FIPS 197) |
| Password | Argon2id v=19 (RFC 9106) |
| Signatures | Ed25519 (RFC 8032), ECDSA P-256/SHA-256 with RFC 6979 |
| Key agreement | X25519 |
| Arithmetic | 256-bit `U256` + Montgomery `Modulus` |
| Encoding | base64 (strict), hex |
| Protocol/format | SCRAM-SHA-256 (client/server/verifier), X.509 parsing, DER reader/writer |

Absent: RSA, SHA-1, AES-CBC/CTR, the TLS 1.2 PRF, secp256k1, X448, P-384,
certificate generation, CRL signature verification, OCSP.

Everything is custom and unaudited. `rusty_crypto/src/lib.rs` states the crate
“has not been independently audited and makes no formal side-channel
guarantees”. AES avoids lookup tables at source level but is not validated on
silicon against a formal side-channel model; P-256 and Ed25519 make
source-level constant-time claims only. There is an internal documentation
inconsistency: `gcm.rs` says AES uses table lookups while `aes.rs` says the
S-box is table-free.

## 9. Unsafe boundary

Policy: `rusty_sys/src/lib.rs` is the only crate allowed `unsafe`
(`#![allow(unsafe_code)]`, `#![deny(unsafe_op_in_unsafe_fn)]`); every other
crate declares `#![forbid(unsafe_code)]`.

A repository-wide count of the `rusty_sys` source finds 237 keyword
occurrences: 203 `unsafe {` blocks, 13 `unsafe fn`, 14 `unsafe extern "C"`
blocks and one `unsafe impl` (`unsafe impl Send for IoUring` in
`io_uring.rs`). By file the largest counts are `simd.rs` (45), `net.rs` (33),
`process.rs` (28), `io_uring.rs` (26), `locale.rs` (21), `proc.rs` (18) and
`unix.rs` (15).

The crate wraps raw descriptors as `OwnedFd`. Linux-only modules are gated
`#[cfg(target_os = "linux")]`, Unix-only ones `#[cfg(unix)]`, and non-Unix
targets hit `compile_error!`. SIMD kernels dispatch at runtime
(`is_x86_feature_detected!("avx2")`, NEON cfg) with scalar reference
implementations.

## 10. Security test matrix

`rusty_crypto/tests/`:

- `vectors.rs`: SHA-256/512/MD5 known vectors and million-`a` streaming; HMAC
  RFC 4231; PBKDF2 vectors and invalid parameters; HKDF RFC 5869 cases 1-3;
  ChaCha20/Poly1305 RFC 8439; AEAD round-trip, tamper, wrong AAD/nonce,
  failure leaves the buffer untouched; base64/hex; `ct_eq`; `zeroize`; random;
  SASLprep; SCRAM round-trip, one-shot helpers, reference-implementation
  match, wrong password, bad server signature, nonce mismatch,
  channel-binding mismatch, verifier format/parse errors, iteration/salt/nonce
  validation, username escaping.
- `sha384.rs`: SHA-384/512-256/512-224 vectors, streaming, HMAC-SHA-384,
  HKDF-SHA-384.
- `rfc8032.rs`: Ed25519 RFC 8032 tests 1-3, a 1024-byte message and
  SHA(abc).
- `tls.rs`: Ed25519 non-canonical `S`, invalid points, bad signatures and
  lengths; P-256 RFC 6979 and CAVP vectors, out-of-range scalars/keys, invalid
  public keys; DER acceptance/rejection; X.509 Ed25519/ECDSA parse,
  self-signature, tampered signature, SAN, validity, PEM, malformed input, OID
  decoding.
- `tls_crypto.rs`: AES FIPS-197 128/192/256; GCM spec cases 2-6 and CAVP;
  tag/AAD/nonce/tag-length/key-length rejection; BLAKE2b RFC 7693; Argon2id
  RFC 9106; HChaCha20 and XChaCha20-Poly1305 draft vectors; HKDF-SHA512; AES
  and P-256 timing smoke tests.

`rusty_tls`:

- `stream_tests.rs`: certificate handshakes (Ed25519/P-256), wrong hostname,
  expired certificate, client without CA, HelloRetryRequest transcript against
  RFC 8448, mutual TLS (both schemes and SHA-384), wrong client CA, key update
  (including SHA-384, sequence reset, before-handshake rejection), resumption
  `psk_dhe_ke`/`psk_ke`, binder mismatch, AES-128/256 handshake and records,
  server-initiated key update, SHA-384 HRR/resumption, unsupported suite.
- `certificate_tests.rs`: hostname exact/wildcard/non-leading wildcard;
  valid Ed25519/P-256 chains; intermediate chains; wrong hostname;
  expired/not-yet-valid; wrong CA; tampered signature; unknown critical
  extension; missing SAN; CertificateVerify scheme mismatch; non-CA
  intermediate; pathLen; CA keyUsage; leaf keyUsage; EKU server/client;
  permitted/excluded DNS name constraints; IPv4/IPv6 SANs and IP constraints;
  trust-anchor termination; duplicate extension; empty subject; CRL
  revoked/unrevoked.
- `tests/handshake.rs`: in-memory handshake, bidirectional echo, empty data vs
  close, close_notify, large data across records, oversized record,
  CA/identity misuse, invalid server name, ALPN.

Fuzzing: there are no cargo-fuzz/libFuzzer targets. The only fuzz harness is
SQL differential fuzzing in `rusty_testkit` (`SqlFuzzer`, `run_fuzz`,
`minimize`, `replay`). There are no fuzz targets for TLS, X.509, DER, SCRAM or
the HTTP parser.

Differential/reference suites exist in `rusty_bench`, `rusty_client`,
`rusty_psql`, `rusty_dump` and `rusty_testkit` against stock PostgreSQL.

There are no Kani harnesses.

## 11. Error taxonomy

- `CryptoError` (`rusty_crypto/src/error.rs`): `InvalidLength`,
  `AuthenticationFailed`, `InvalidInput(String)`, `RandomUnavailable`, `Utf8`.
- `TlsError` (`rusty_tls/src/error.rs`): `Io`, `Alert(u8)`, `Crypto(String)`,
  `Handshake(String)`, `Unsupported(String)`, `RecordOverflow`.
  `alert_description` maps `Alert(n)` to `n`, `RecordOverflow` to 22,
  `Crypto` to 20 (bad_record_mac), `Handshake`/`Unsupported` to 40.
- `pgadmin_server::Error`: HTTP status plus message, extra headers and an
  optional SQLSTATE; constructors for 400, 401, 403, 404, 405, 500, 502, 504.
- `CatalogError`: `NotFound`, `Duplicate`, `InvalidName`, `PermissionDenied`,
  `OutOfOids`, `InvalidOperation`, `Corrupt`, `Storage`.
- `ExecError`: `Plan`, `Type`, `Function`, `InvalidBatch`,
  `OutOfMemory { requested, used, limit }`, `Unsupported`, `Cancelled`,
  `LockNotAvailable`, `Deadlock`, `Io`, with SQLSTATE `XX000`, `22000`,
  `53200`, `0A000`, `57014`, `55P03`, `40P01`, `58030`.
- `DbError` carries SQLSTATEs such as `28P01` (bad credentials), `28000`
  (no HBA entry), `08P01` (protocol violation) and `57014` (cancelled).

## 12. Known gaps

1. **No SCRAM channel binding** despite ADR-0006; `ScramServer` rejects `p=`
   and the client hardcodes `c=biws` (`rusty_crypto/src/scram.rs`).
2. **RLS is not enforced**: it is parsed, deparsed and dumped only
   (`rusty_sql/src/parser.rs`, `rusty_dump`), with no row-security filter in
   `rusty_exec`/`rusty_planner`.
3. **ACLs are not enforced by the executor**: `Catalog::check_access` allows
   only superuser/owner and ignores the ACL; `has_privilege` has no non-test
   callers (`rusty_catalog/src/catalog.rs`).
4. **No Kani proofs** anywhere, though `SECURITY.md` and ADR-0006 list them.
5. **No crypto/TLS fuzz targets**; only SQL differential fuzzing exists.
6. **CRL checking is optional and unauthenticated**: the CRL signature is not
   verified, and there is no OCSP (`rusty_tls/src/certificate.rs`).
7. **Resumption sessions never expire**: `MemorySessionCache` has no TTL,
   `ticket_lifetime` is unused, and `obfuscated_ticket_age` is always 0 and
   ignored (`rusty_tls/src/session.rs`, `rusty_tls/src/stream.rs`).
8. **No 0-RTT**: tickets always advertise `max_early_data = 0`
   (`rusty_tls/src/stream.rs`).
9. **Admin HTTP is plaintext by default**: the cookie lacks `Secure` unless
   `PGADMIN_TLS` is set, and HSTS is conditional
   (`pgadmin_server/src/session.rs`, `middleware.rs`).
10. **Admin database connections disable TLS**:
    `.with_sslmode(SslMode::Disable)` with the comment “The client does not
    implement TLS; negotiate in plaintext”
    (`pgadmin_server/src/connector.rs`).
11. **Weak default admin credentials**: `admin`/`secret` when
    `PGADMIN_ADMIN_USER`/`PGADMIN_ADMIN_PASSWORD` are unset
    (`pgadmin_server/src/app.rs`).
12. **No password policy**: only non-empty is required, and self-service
    password change needs no old password
    (`pgadmin_server/src/app.rs`).
13. **Panic isolation does not hold in release**: `catch_unwind` is used, but
    the release profile is `panic = "abort"`.
14. **Secret-bearing `Debug` derives**: `CertificateKey` prints the private
    key, `Session` prints the PSK, `ScramKeys` prints keys and salt.
15. **Zeroization is partial**: nothing zeroizes SCRAM state,
    `ChaCha20Poly1305::key`, AES round keys, Argon2 memory or TLS traffic
    secrets.
16. **The non-Unix random fallback is xorshift**, explicitly not a CSPRNG
    (`pgadmin_server/src/random.rs`).
17. **CSP permits inline styles** (`style-src 'self' 'unsafe-inline'`).
18. **Private keys must be unencrypted PKCS#8**; there is no
    passphrase-protected key support (`rusty_tls/src/identity.rs`).
19. **Chain building ignores AKI/SKI** and caps depth at 8
    (`rusty_tls/src/certificate.rs`).
20. **Plain certificate verification wrappers are test-only**; production
    callers must use the `_with_crl` entry points
    (`rusty_tls/src/certificate.rs`).
21. **No TLS 1.2 and no RSA** (documented unsupported)
    (`rusty_tls/src/lib.rs`).
22. **Admin state is in memory**: sessions, audit, jobs and rate limits are
    lost on restart (`pgadmin_server/src/app.rs`).
23. **`Pbkdf2Verifier` is exported but unused**; `UserStore` uses Argon2id
    (`pgadmin_server/src/auth.rs`).
24. **`rusty_sys` is Unix-only**: non-Unix builds hit `compile_error!`
    (`rusty_sys/src/lib.rs`).
25. **The server identity can be anonymous**: without `ssl_cert_file`/
    `ssl_key_file`, TLS encrypts but does not authenticate the server
    (`rusty_server/src/server.rs`, `rusty_tls/src/identity.rs`).

## 13. Complexity notes

- Hashes/MAC/KDF are O(n) in input. PBKDF2 is O(iterations) HMACs and
  allocates a `Vec` per block; HKDF expand allocates one `Vec` per block
  (`rusty_crypto/src/kdf.rs`).
- Argon2id is O(memory) space and O(passes × memory) time, capped at 1 GiB;
  `parallelism > 1` spawns scoped threads with per-lane buffers
  (`rusty_crypto/src/argon2.rs`).
- AES S-box inversion is a fixed chain of GF(2^8) operations (table-free, but
  slower than T-table AES); GCM keystream is per 16-byte block and GHASH is 128
  mask-based iterations per block (`rusty_crypto/src/aes.rs`,
  `rusty_crypto/src/gcm.rs`).
- ChaCha20 is 20 rounds per 64-byte block; Poly1305 is O(message/16) limb
  multiplications.
- Ed25519 uses fixed 256-bit double-and-add-always scalar multiplication plus
  a fixed square-and-multiply inversion; verification does two scalar
  multiplications (`rusty_crypto/src/ed25519.rs`).
- P-256 uses a fixed 4-bit window scanning all 16 precomputed entries per
  window (64 windows), so O(256) point operations regardless of the scalar;
  `reduce_wide` is a fixed 512-bit long division (`rusty_crypto/src/p256.rs`,
  `rusty_crypto/src/bigint.rs`).
- X25519 is 255 Montgomery-ladder iterations with branch-free swaps
  (`rusty_tls/src/x25519.rs`).
- TLS handshake transcript hashing is O(handshake bytes); chain building is
  O(depth × intermediates) with depth ≤ 8 and re-parses the CA bundle per
  connection; record processing is O(record length) with AEAD per record.
- The admin HTTP request parser is linear with hard caps; header/cookie lookups
  are linear over at most 64 headers; `SessionStore::active_count` scans all
  sessions under a mutex on every request; the rate limiter scans all keys when
  at capacity; audit paging is O(offset); JSON nesting is capped at 64
  (`pgadmin_server/src/http.rs`, `middleware.rs`, `ratelimit.rs`, `json.rs`).
