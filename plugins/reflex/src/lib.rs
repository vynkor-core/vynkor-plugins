//! `reflex`: a small local model that recognises short commands.
//!
//! It only decides. The `agent` plugin checks the decision against the live
//! tool catalog and carries it out; everything else goes to the big model.

pub mod cards;
pub mod clock;
pub mod fetch;
pub mod home;
pub mod model;
pub mod route;
pub mod rules;
