pub mod disk;
pub mod error;
pub mod page;

pub use disk::DiskManager;
pub use error::{Error, Result};
pub use page::{PAGE_SIZE, PageBuf, PageId};
