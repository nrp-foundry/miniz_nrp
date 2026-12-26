# Architecture Overview — miniz_nrp

> Keep this document concise and high-signal so any engineer or coding agent can understand the system in one read. Update it when boundaries or data flows change.

## System Summary

Zero-dependency Rust port comprising `src/deflate.rs` and `src/inflate.rs` (bit-identical `miniz` v3.1.0 core), `src/tables.rs`, optional `src/zip.rs` (`no_std` + `alloc` and `std` streaming `.zip` archives), and `src/io.rs` (`std::io::Read`/`Write` adapters).

## Components & Boundaries

| Component | Location | Responsibility |
| :--- | :--- | :--- |
| _TBD_ | _TBD_ | _Populate as core modules are created._ |

## Key Invariants & Contracts

Zero external dependencies, `#![forbid(unsafe_code)]`, `#![no_std]` + `alloc` readiness, Zip-Slip path sanitization + CRC-32 validation in `zip.rs`, and byte-for-byte parity with `miniz` v3.1.0.

## External Integrations & Data Stores

- _List external APIs, databases, queues, or third-party services as they are added._

## Decision History

Significant architectural choices are recorded in [`docs/decisions/`](./decisions/0000-template.md).
