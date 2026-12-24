//! Client-side GUI for the probe layer.

pub mod gui;
pub mod link;

/// What a device's panel says when a request ends without a response.
pub(crate) const UNANSWERED: &str =
    "No answer: the server is unreachable or still waiting on the device, or the logged-in user \
     lacks permission";
