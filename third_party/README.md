# Backported Rust crates

These local crates preserve the locked GTK 3 dependency versions while carrying
two narrow security fixes. Sources were copied from the corresponding exact
crates.io `.crate` archives; SHA-256 values below match `Cargo.lock` checksums.
Each crate retains its upstream package name, version, manifest metadata, and
license files.

| Crate | Version | crates.io archive SHA-256 | Local change |
| --- | --- | --- | --- |
| `glib` | 0.18.5 | `233daaf6e83ae6a12a52055f568f9d7cf4671dabb78ff9560ab6da230ce00ee5` | `VariantStrIter::impl_get` passes the output pointer as `&mut p`. |
| `glib-macros` | 0.18.5 | `0bb0228f477c0900c880fd78c8759b95c7636dbd7842707f49e132378aa2acdc` | Uses the compatible `proc-macro-error3` package under the existing Rust dependency name. |
| `gtk3-macros` | 0.18.2 | `52ff3c5b21f14f0736fed6dcfc0bfb4225ebf5725f3c0209edeec181e4d73e9d` | Uses the compatible `proc-macro-error3` package under the existing Rust dependency name. |
| `softbuffer` | 0.4.6 | `18051cdd562e792cad055119e0cdb2cfc137e44e3987532e0f9659a77931bb08` | Removes its Core Animation sublayer when a macOS surface is dropped. |

The GLib change follows [gtk-rs-core PR 1343](https://github.com/gtk-rs/gtk-rs-core/pull/1343)
and Debian's [rust-glib 0.18.5-7 patch 0007](https://sources.debian.org/patches/rust-glib-0.18/0.18.5-7/).
Both address the unsound variadic out-parameter in `VariantStrIter::impl_get`.

`proc-macro-error` 1.x is unmaintained. Both macro crates use only the
`proc_macro_error`, `abort!`, and `abort_call_site!` APIs, which
`proc-macro-error3` 3.1.1 provides. Its attribute expansion uses the canonical
`proc_macro_error3` crate path, so each macro crate root aliases the existing
dependency name to that path. Its archive checksum is recorded in `Cargo.lock`;
it is fetched as a normal registry dependency.

The dependency graph continues to use GTK 3 with the existing feature set. The
vendored subset contains the upstream build sources and license files.
