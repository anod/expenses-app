//! Microsoft Graph access: the HTTP client, the workbook resolver, the snapshot reader and the
//! Excel backup writer.

pub mod client;
pub mod excel_writer;
pub mod reader;
pub mod resolver;
pub mod services;

pub use client::{GraphClient, GraphClientOptions};
pub use excel_writer::{ExcelWriter, SyncMode, SyncOptions};
pub use reader::GraphReader;
pub use resolver::{DriveItemRef, SharingUrl, WorkbookResolver};
pub use services::GraphServices;
