# fuzz — cargo-fuzz targets for untrusted-input parsers

Coverage-guided fuzzing for the parsers that accept bytes from outside the
trust boundary. This directory is deliberately **detached from the workspace**
(its own empty `[workspace]` table in `Cargo.toml`) so that:

- `cargo test --workspace` never tries to build these targets, and
- the workspace keeps building on stable, while these require nightly + libFuzzer.

Design-stage rationale lives in `docs/delta/README.md` (Phase 0, item 3).

## Targets

| target | entry point | why it matters |
|---|---|---|
| `inspect_sov` | `sovereign_pack::inspect(&[u8])` | A `.sov` upload is untrusted: zstd decode → tar walk → `manifest.json` parse. |
| `validate_sov` | `sovereign_pack::validate(&[u8])` | Same decode path plus `checksums.sha256` parsing and per-entry hash comparison. |
| `manifest_json` | `serde_json::from_slice::<SovManifest>` + `RuntimeKind::from_str` | No compression barrier, so the fuzzer explores the JSON schema and semantic `validate()` directly. |

`sovereign-pack` was chosen as the first surface because its dependencies are
light (serde, sha2, tar, zstd) so sanitizer builds stay fast, while the archive
format has the deepest parsing. Text parsers that already carry proptests
(`parse_ttl`, `parse_scopes`) were not duplicated here.

## Running

Requires a nightly toolchain and `cargo-fuzz`:

```
rustup toolchain install nightly --profile minimal
cargo install --locked cargo-fuzz
```

Run one target (add `-runs=` / `-max_total_time=` to bound it):

```
cargo +nightly fuzz run manifest_json -- -runs=20000
```

> **`+nightly` is required.** Without it cargo-fuzz invokes the stable
> toolchain, which rejects the `-Zsanitizer` flags with
> "the option `Z` is only accepted on the nightly compiler".

### Windows note (MSVC)

The fuzz binaries dynamically link `clang_rt.asan_dynamic-x86_64.dll`, which
MSVC installs under its toolchain `bin\` directory but does **not** put on
`PATH`. Without it the target fails to launch with `0xC0000135`
(`STATUS_DLL_NOT_FOUND`) — the build itself succeeds, so the error looks
like a runtime mystery. Put it on `PATH` first:

```
$msvc = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\" +
        "VC\Tools\MSVC\<version>\bin\Hostx64\x64"
$env:PATH = "$msvc;$env:PATH"
cargo +nightly fuzz run inspect_sov -- -runs=20000
```

Linux/macOS (and therefore CI) need no such step.

## Corpus

`corpus/<target>/` is committed: `valid.sov` / `valid.json` are seeds that get
the fuzzer past magic-byte framing (without a seed, `inspect_sov` stalls at
~120 edges on the zstd header; with one it reaches ~950 and into the serde_json
manifest paths). The remaining files are coverage-increasing inputs discovered
by previous runs — 99 KB total, worth keeping.

Regenerate the seeds after changing the `SovManifest` shape:

```
cargo run -p sovereign-pack --example gen_corpus
```

`artifacts/` is gitignored on purpose: a file there means an open defect.
