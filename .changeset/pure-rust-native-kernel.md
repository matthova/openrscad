---
"openrscad-release-root": minor
---

native builds can use the pure-Rust Manifold kernel: build with `--no-default-features` (optionally `--features parallel`) to drop the C++ Manifold dependency, cmake and the C++ toolchain; the C++ kernel stays the default. `openrscad-geom` gains `cpp-kernel` and `parallel` features and a `DefaultKernel` alias, and `xtask kernels` compares and times the two kernels
