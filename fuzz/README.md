<!--
Fuzz manifest for the mappy AOF path.

Initialised 2026-12-22 by Reynard. The `mappy` sub-workspace is excluded from
the parent workspace in ../Cargo.toml, so `cargo fuzz` builds this crate on its
own with tempfile pinned to git.sly.so/kade/tempfile (Sly Pact, no crates.io).

Targets:
  aof_analyze   -- analyze_aof() over arbitrary bytes; the scan + compacted_line
                   + serde_json path the daemon runs at startup.
  aof_roundtrip -- analyze_aof() then compact_aof(): the report must describe
                   the written file, and replay(compact(x)) == replay(x).
  varint_decode -- VarIntEncoder::decode_u64/decode_u32 over arbitrary bytes.

Seeds in corpus/<target>/ are valid AOF lines and short varint encodings so the
fuzzer starts inside the grammar instead of rediscovering JSON.
-->

# mappy fuzz manifest

## Receipts

| date | target | toolchain | runs | result |
|---|---|---|---|---|
| 2026-12-22 | `aof_analyze` | stable 1.102.0, `-s none` | 486,782 in 61s | no crash; 3,934 new units; peak RSS 71 MiB |
| 2026-12-22 | `aof_analyze` | stable 1.102.0, `debug`, coverage flags (r's `scripts/fuzz/rust-fuzz.sh`) | 182,956 in 46s | no crash; `ft: 4754`, 425 corpus units; coverage instrumentation live |

Everything is a number with its profile attached: that run is a **release**
build with **debug assertions on** (`cargo-fuzz` default) and **no sanitizer**
(`-s none`). A run with ASan is a different number and is not comparable.

## What does not work yet, and why

- **ASan needs nightly.** `cargo-fuzz` passes `-Zsanitizer=address` by
  default, and `-Z` is rejected by a stable toolchain during cargo-fuzz's own
  `rustc --print` probe -- before `RUSTC_BOOTSTRAP=1` could help. This host has
  no rustup and no nightly, so the default build fails here; `-s none` is the
  documented way around it (the same default as r's `scripts/fuzz/rust-fuzz.sh`).
  The `rustc-nightly` arch-pkgs plan is what closes this gap on a build box.
- **`--target <triple>` is not `--target <fuzz target>`.** cargo-fuzz's `--target`
  is a rustc triple; the fuzz target is a positional argument:
  `cargo fuzz build -s none aof_analyze`.

## Running

    cargo fuzz build -s none aof_analyze
    cargo fuzz run   -s none aof_analyze -- -max_total_time=60 -print_final_stats=1

`cargo-fuzz` itself is packaged from git.sly.so/kade/cargo-fuzz
(arch-pkgs `pkgs/cargo-fuzz`).
