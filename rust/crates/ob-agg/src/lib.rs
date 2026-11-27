//! `ob-agg`: the cross-venue view of the order books.
//!
//! Each venue's book is read through an `ob_sync::BookReader`. An [`Aggregator`] (one per
//! reading thread) keeps a cached copy of each, decides which venues are healthy enough to
//! use, and answers cross-venue queries: best bid and ask, the best N levels, volume
//! available at a price, the price of a volume, and fee-aware optimal execution.
//!
//! Queries never allocate: results are fixed-capacity ([`Quotes`], [`Volume`]).
#![forbid(unsafe_code)]

mod aggregator;
mod execution;
mod quotes;

pub use aggregator::{Aggregator, DEFAULT_MAX_AGE, Exclusion, VenueConfig, VenueState};
pub use execution::{Action, ChildOrder, ExecutionPlan, PPM};
pub use quotes::{MAX_VENUES, Quote, Quotes, VenueId, VenueVolume, Volume};
