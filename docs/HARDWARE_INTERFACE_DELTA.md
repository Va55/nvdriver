# Hardware interface delta (epic #1034)

The first step toward composable hardware support is a reproducible comparison of the existing chip-profile metadata. This offline host example uses the authoritative Rust `ChipProfile` and generated baseline `CHIPS` table, not a duplicate list. It does not access a GPU or change production dispatch.

```sh
cargo run -p nv-rs-core --example chip_interface_delta -- 17:2 19:2
cargo test -p nv-rs-core --example chip_interface_delta
```

Inputs are hexadecimal BOOT42 architecture:implementation identifiers, not PCI IDs. Unknown discrete tuples (including newer chips not in the baseline table) are rejected for review rather than inheriting an unverified profile. Matching metadata identifies candidates for reuse, not proof of compatible register semantics or physical support. Changes identify review targets.

The initial comparison covers MMU, primary compute/3D/channel/copy/usermode classes and GSP firmware selection metadata. Board/fuse topology, protocol versions, other engines, resource dependencies, and physical qualification remain outside this tool's current scope. Existing generated driver profiles remain the authority for release-specific ABI layouts. Future contributions should extend this report using verified component contracts and evidence rather than introduce a second production dispatch path.

The [stock Windows RM captures in #2134](https://github.com/nvdriver/nvdriver/issues/2134)
are inventory evidence for the RTX 3070 Ti (`10de:2482`) and GTX 1060 6GB
(`10de:1c03`). Their engine and class lists can inform metadata comparisons.
Neither capture ran `nvidia_rs.ko` on Linux, enumerated a Vulkan device under
nvdriver, or tested rendering under it.

Refs #1034 and #401.
