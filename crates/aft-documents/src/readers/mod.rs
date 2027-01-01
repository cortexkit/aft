//! One module per family of formats. A reader takes bytes and [`Limits`](crate::Limits)
//! and gives a [`DocumentText`](crate::DocumentText) or the reason why there is none.

pub mod epub;
pub mod mail;
pub(crate) mod odf;
pub mod pdf;
pub mod sheets;
pub mod slides;
pub mod word;
