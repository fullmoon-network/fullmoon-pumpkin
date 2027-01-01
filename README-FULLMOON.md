# Fullmoon Pumpkin (High-Performance Rust Minecraft Server Fork)

A performance-tuned fork of [Pumpkin-MC/Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) built and operated in production by **Fullmoon Network**, focused on ARM64 (Neoverse-N1) throughput, low MSPT under dense entities, Velocity modern forwarding, and PatchBukkit plugin ABI compatibility.

## Highlights
- **Neoverse-N1 & Tick-Loop Optimizations (`S4C11`–`S4C23`)**:
  - Inline masked palette lookup, batched pathfinding neighbor scan, and `u32` `PathType` bitmask.
  - Lock-free `EntityIndex` fast-path (`Vec<BoundingBox>`), TLS scratch buffers in `push_entities`, and cold-split chunk reads.
  - `mimalloc` global allocator enabled by default in `crates/pumpkin`.
- **Plugin & WIT Extensions (`v0.2`)**:
  - Extended `pumpkin-plugin-wit/v0.2/event.wit` with `death-source` and mutable `entity-death` drops for full Bukkit/PatchBukkit parity.
- **Production Verified**:
  - Tested behind Velocity 4.4.2 (modern forwarding) with live Java Edition gameplay and PatchBukkit plugins on ARM64 Linux.

## Building

### Native (x86_64 / ARM64)
```bash
cargo build --release --bin pumpkin
```

### ARM64 Neoverse-N1 Cross-Build
```bash
RUSTFLAGS="-C target-cpu=neoverse-n1" cargo build --release --target aarch64-unknown-linux-gnu --bin pumpkin
```

## Running Bukkit / Spigot / Paper Plugins
To run existing Java `.jar` plugins (such as WorldEdit, CoreProtect, or Vault) on this server, pair it with our companion bridge fork:
- **[fullmoon-network/fullmoon-patchbukkit](https://github.com/fullmoon-network/fullmoon-patchbukkit)**

## License & Attribution
This repository is a derivative work of [Pumpkin-MC/Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) and is licensed under the **GNU General Public License v3.0 (GPL-3.0)** (see `LICENSE`).
The `pumpkin-plugin-api`, `pumpkin-plugin-wit`, and `pumpkin-utils` crates retain their upstream dual MIT / Apache-2.0 licenses.
