//! GraphQL query modules (non-entity, domain-specific).

pub mod acquisition_readiness;
pub mod artwork;
pub mod backup;
pub mod content_status;
pub mod filesystem;
pub mod genres;
pub mod monitoring;
pub mod resume;
pub mod source_capabilities;
pub mod statistics;
pub mod system_health;

pub use acquisition_readiness::AcquisitionReadinessQueries;
pub use artwork::ArtworkQueries;
pub use backup::BackupQueries;
pub use content_status::ContentStatusQueries;
pub use filesystem::FilesystemQueries;
pub use genres::GenreQueries;
pub use monitoring::MonitoringQueries;
pub use resume::ResumeQueries;
pub use source_capabilities::SourceCapabilityQueries;
pub use statistics::StatisticsQueries;
pub use system_health::SystemHealthQueries;
