//! Presentation shared by editors made of an overview, sections and a review:
//! the list cursor and common key handling ([`nav`]) and the drawing of the
//! list/inspector and text screens ([`render`]).
//!
//! Nothing here knows what is being edited. Inputs are strings, ratatui
//! lines and `TextEdit`; validation, preview, save and availability belong to
//! the editor that uses it and, behind it, to Layer 2.
pub mod nav;
pub mod render;
