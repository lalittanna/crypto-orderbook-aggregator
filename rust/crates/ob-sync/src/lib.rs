//! `ob-sync`: lock-free publication of order books from one writer thread to many
//! reader threads.
//!
//! * [`seqlock`]: the primitive, a single-writer sequence lock over 64-bit words, written
//!   to be correct under the Rust/C++ memory model (atomics + fences), not just on x86.
//! * [`book`]: a book published after every message, with the venue's health; readers
//!   get the top of book (one cache line) or the full depth, always as of a whole message.
//! * [`spsc`]: a bounded single-producer single-consumer queue of fixed-size records that
//!   never makes the producer wait.
//!
//! The crate contains no `unsafe` code, and the compiler enforces that.
#![forbid(unsafe_code)]

pub mod book;
pub mod seqlock;
pub mod spsc;

pub use book::{
    BookMeta, BookPublisher, BookReader, DEPTH, Snapshot, Top, TopOverlay, VenueStatus,
    book_channel,
};
