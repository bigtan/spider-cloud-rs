#![forbid(unsafe_code)]

pub mod baidu;
pub mod cloud189;
pub mod config;
pub mod coordinator;
pub mod digest;
pub mod error;
pub(crate) mod io;

pub use baidu::BaiduPanUploader;
pub use cloud189::Cloud189Uploader;
pub use config::{BaiduUploaderConfig, Cloud189UploaderConfig, UploadersConfig};
pub use coordinator::{
    UploadAttempt, UploadCoordinator, UploadResult, UploadSkippedReason, Uploader,
};
pub use digest::{
    DigestRequirements, FileDigests, PartSpec, compute_file_digests, compute_file_digests_for,
};
pub use error::{Result, UploadError};
