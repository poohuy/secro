# secro
Privacy focused Servo engine fork

Secro is an embeddable web engine for desktop applications. Its Rust library is
`components/servo`, and its C interface is `ffi/capi`. The engine includes
the networking, storage, script, layout and rendering components used by those
interfaces. The host application supplies the window and handles user permission
prompts.

The source is derived from Servo revision
`b26e81f4f32e7cd643887098132c3dfa87e592fb` and incorporates selected engine updates
through `70d181a98ecbac4f3b3e7f31f6d60b4e877b489c`. Fork changes include partitioning
of cookies and the HTTP cache by top-level site, isolation of private-profile
storage, and permission checks for connections to local network addresses.
Give each application its own profile and cache directories when embedding.

## Checking the engine

Install the pinned Rust toolchain and the native Servo build dependencies for
your desktop platform. From the repository root, run

```sh
cargo check --locked -p servo -p servo-capi
cargo test --locked -p servo-system-resolver -p servo-storage -p vedro
```

The network test suite uses local sockets. Run it with

```sh
cargo test --locked -p servo-net -- --test-threads=1
```

The C integration suite in `tests/capi` additionally requires `cargo-c` to build
and link an embedding application against the exported library and headers.
