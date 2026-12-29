//! Performance budget definitions, deterministic wire/allocation gates,
//! baseline regression comparison, soak/leak gate, and release latency/throughput gate runner.

pub mod alloc_counter;
pub mod budget;
pub mod compare;
pub mod fixtures;
pub mod gates;
pub mod m1_gates;
pub mod m2_m3_gates;
pub mod mobile_gates;
pub mod relay_gates;
pub mod soak;
pub mod stability_gates;
pub mod usp_gates;
pub mod wave2_gates;
