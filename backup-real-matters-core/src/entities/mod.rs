pub mod object;
pub mod snapshot;
pub mod snapshot_file;

pub mod prelude {
    pub use super::object::Entity as Object;
    pub use super::snapshot::Entity as Snapshot;
    pub use super::snapshot_file::Entity as SnapshotFile;
}
