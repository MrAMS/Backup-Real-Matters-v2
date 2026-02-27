use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "snapshots")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub created_at: i64,
    pub file_count: Option<i64>,
    pub added_count: Option<i64>,
    pub deleted_count: Option<i64>,
    pub modified_count: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::snapshot_file::Entity")]
    SnapshotFile,
}

impl Related<super::snapshot_file::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::SnapshotFile.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
