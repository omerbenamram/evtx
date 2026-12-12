//! Offline extraction/parsing/rendering of Windows Event Log templates (`WEVT_TEMPLATE`).
//!
//! EVTX records often contain *template instances* (substitution values), while the corresponding
//! *template definitions* are stored in provider PE resources under the `WEVT_TEMPLATE` type.
//! This module provides the pieces needed to build an offline cache and render events without
//! calling Windows APIs.
//!
//! Cache I/O, manifest parsing and rendering are available with default features disabled.
//! Enable the `wevt_templates` feature to extract PE resources or load provider messages.
//!
//! The implementation is split into a few focused submodules:
//! - `extract`: minimal, bounds-checked PE/RSRC parsing to extract `WEVT_TEMPLATE` blobs
//! - `manifest`: spec-backed parsing of the CRIM/WEVT payload, plus stable join keys
//! - `render`: offline rendering helpers for WEVT “inline-name” BinXML (built via the production IR pipeline)
//! - `temp`: helpers for enumerating `TTBL`/`TEMP` entries within a blob (useful for indexing)
//!
//! References:
//! - `docs/wevt_templates.md` (project notes + curated links)
//! - MS-EVEN6 (BinXml inline names + NameHash)
//! - libfwevt manifest format documentation / reference implementation

pub mod manifest;
#[cfg(feature = "wevt_templates")]
pub mod messages;

/// `TEMP` layout: a fixed 40-byte header, then the BinXML fragment.
pub(crate) use crate::carve::manifests::TEMP_HEADER_SIZE;

mod cache;
#[cfg(feature = "wevt_templates")]
mod error;
#[cfg(feature = "wevt_templates")]
mod extract;
mod render;
mod temp;
mod types;
pub mod wevtcache;

pub use cache::{WevtCache, WevtCacheError, normalize_guid};
#[cfg(feature = "wevt_templates")]
pub use error::WevtTemplateExtractError;
#[cfg(feature = "wevt_templates")]
pub use extract::{
    PeResource, RT_MESSAGETABLE, ResourceIdentifier, WevtTemplateResource, extract_resources,
    extract_wevt_template_resources,
};
pub use render::{
    render_temp_to_xml, render_temp_to_xml_with_values, render_template_definition_to_xml,
    render_template_definition_to_xml_with_values,
};
pub use temp::extract_temp_templates_from_wevt_blob;
pub use types::{WevtTempTemplateHeader, WevtTempTemplateRef};
pub use wevtcache::{WevtCacheFileError, WevtCacheReader, WevtCacheWriter, for_each_crim_blob};
