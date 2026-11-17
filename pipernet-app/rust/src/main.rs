//! PiperNet in Rust.  Run from the `rust` folder:
//!
//!     cargo run --release -- up
//!
//! Each module mirrors the Python file of the same name.

mod bench;
mod cli;
mod crypto;
mod error;
mod files;
mod middleout;
mod network;
mod node;
mod server;
mod sim;
mod sites;
#[cfg(test)]
mod tests;

fn main() {
    cli::run();
}
