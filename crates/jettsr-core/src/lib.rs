pub mod clock;
pub mod config;
pub mod mux;
pub mod nal;
pub mod packet;
pub mod seams;
pub mod stats;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
