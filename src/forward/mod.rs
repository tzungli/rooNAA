//! Network output forwarding backends (DLNA MediaRenderer & Roo Bridge v1 sender).
//! Allows rooNAA to act as a bit-perfect network bridge / upsampling server without a local USB DAC.

pub mod bridge_out;
pub mod dlna_out;
pub mod loopback_in;
