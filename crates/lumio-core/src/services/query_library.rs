use crate::error::AppError;
use crate::query_library::{self, QueryNode};
use std::path::PathBuf;
use crate::util::config_dir;
use crate::core::{AppHandle};

fn legacy_library_path(app: &AppHandle) -> Result<PathBuf, AppError> {
    Ok(config_dir(app)?.join("query_library.json"))
}

pub(crate) fn library_dir(app: &AppHandle) -> Result<PathBuf, AppError> {
    Ok(config_dir(app)?.join("saved_queries"))
}
pub fn load_query_library(app: AppHandle) -> Result<Vec<QueryNode>, AppError> {
    let dir = library_dir(&app)?;
    query_library::migrate_legacy(&legacy_library_path(&app)?, &dir)?;
    query_library::load(&dir)
}

/// Saves the full list `nodes`, edited from `base` (the list as last loaded or saved); returns the list
/// stored, which also holds what another window saved meanwhile.
pub fn save_query_library(app: AppHandle, base: Vec<QueryNode>, nodes: Vec<QueryNode>) -> Result<Vec<QueryNode>, AppError> {
    query_library::save_merged(&library_dir(&app)?, &base, &nodes)
}
