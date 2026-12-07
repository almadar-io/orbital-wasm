<div align="center">

# orbital-wasm

**The Almadar kernel as WebAssembly for JavaScript hosts, published to npm as `@almadar/kernel`.**

[![CI](https://github.com/almadar-io/orbital-wasm/actions/workflows/ci.yml/badge.svg)](https://github.com/almadar-io/orbital-wasm/actions/workflows/ci.yml)
[![npm](https://img.shields.io/npm/v/@almadar/kernel)](https://www.npmjs.com/package/@almadar/kernel)
[![License: FSL-1.1-ALv2](https://img.shields.io/badge/license-FSL--1.1--ALv2-blue)](LICENSE)

</div>

<p align="center"><sub>Part of <a href="https://github.com/almadar-io/orb"><b>Orb</b></a>: a programming language of composable state machines. <a href="https://orb.almadar.io">orb.almadar.io</a></sub></p>

`wasm-bindgen` marshalling over `orbital_core::embed`. It exposes `Kernel` (the client role) and `Server` (the server role, whose I/O the host answers), both speaking the kernel's JSON wire. A failed operation throws a JS `Error`. The same kernel runs natively through [orbital-ffi](https://github.com/almadar-io/orbital-ffi) on iOS and Android.

## Where this fits

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/almadar-io/orb/main/static/img/readme/architecture/orbital-wasm-dark.svg">
  <img src="https://raw.githubusercontent.com/almadar-io/orb/main/static/img/readme/architecture/orbital-wasm-light.svg" width="100%" alt="Where orbital-wasm sits in the Almadar architecture">
</picture>

| Upstream (this repo depends on) | Downstream (depends on this repo) |
|---|---|
| [orbital-core](https://github.com/almadar-io/orbital-core): the embedded kernel it wraps | Browser and Node hosts that load `@almadar/kernel`. The workspace `make install-dev` runs `scripts/build.sh client` here before building the served web client |

## Quick start

Use the package from npm:

```bash
npm install @almadar/kernel
```

The package has two entry points: `@almadar/kernel` (the full kernel, for Node hosts and tools) and `@almadar/kernel/client` (the browser build, without the raw-socket store drivers). The `.wasm` files are exported as `./kernel.wasm` and `./client.wasm`. It requires Node 22 or newer.

## What's inside

| Path | Purpose |
|---|---|
| `src/` | The crate: `api.rs` (`KernelApi`, `ServerApi` over JSON strings), `lib.rs` (the `Kernel` and `Server` wasm-bindgen classes), `credentials.rs`, `stored.rs` |
| `js/` | The `@almadar/kernel` npm package; `scripts/build.sh` builds `pkg/` (full) and `pkg-client/` (client) |
| `js/test/` | Node tests for the built package |
| `tests/` | Crate tests that replay orbital-core's embed goldens |

Cargo features: `full` (default, enables `wire-drivers`) and `wire-drivers`. The client build is `--no-default-features`.

## Development

The crate tests read orbital-core's embed fixtures from a sibling checkout at `../orbital-core` (inside the monorepo that is `orbital-rust/crates/orbital-core`).

```bash
git clone https://github.com/almadar-io/orbital-core ../orbital-core
npm install --no-save --no-package-lock @almadar/core@^10 @almadar/std@^16 @almadar/lolo-ar@^1 @almadar/lolo-sl@^1
cargo test
rustup target add wasm32-unknown-unknown && cargo install wasm-bindgen-cli --version 0.2.126 --locked
cd js && sh scripts/build.sh && npm test
```

- CI (`.github/workflows/ci.yml`) runs the same steps on push and pull request to `main`, with binaryen version_133 for `wasm-opt`.
- Pushing a `js-v*` tag runs `publish-js.yml`, which builds and publishes `@almadar/kernel` under the `next` dist-tag; the orb release smoke promotes it to `latest`.
- Open gaps are tracked in [`Almadar_Gaps.md`](Almadar_Gaps.md). Work on `main` only; there are no feature branches.
- Inside the monorepo this repo is the submodule `orbital-rust/crates/orbital-wasm`.

## Docs

- [Orb documentation](https://orb.almadar.io/docs): the language, the `orb` CLI and how the pieces fit

## License

[Functional Source License 1.1, Apache 2.0 future license](LICENSE) (FSL-1.1-ALv2): free for any use except a competing product or service; each release becomes Apache 2.0 two years after it ships.
