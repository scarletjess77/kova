use std::sync::Mutex;

use kova_engine::engine::{ProfileConsent, ProfileImport};
use kova_engine::store::Profile;
use kova_engine::Error;
use serde::Serialize;
use tauri::State;

use crate::{Eng, R};

/// One preview, bound to its parsed payload. A stale ID cannot consume a newer preview.
pub struct Pending<T>(Mutex<Option<(String, T)>>);

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> Pending<T> {
    pub fn put(&self, value: T) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string();
        *self.0.lock().unwrap() = Some((id.clone(), value));
        id
    }

    pub fn take(&self, id: &str) -> R<T> {
        let mut slot = self.0.lock().unwrap();
        if slot.as_ref().is_some_and(|(current, _)| current == id) {
            return Ok(slot.take().unwrap().1);
        }
        Err(Error::Other("This import preview is no longer available. Open it again".into()))
    }
}

#[derive(Clone, Serialize)]
pub struct Preview {
    id: String,
    authorities: usize,
    name: String,
}

#[cfg(test)]
impl Preview {
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Pending<ProfileConsent> {
    pub fn preview(&self, import: ProfileConsent) -> Preview {
        let authorities = import.authorities();
        let name = import.name().to_owned();
        Preview { id: self.put(import), authorities, name }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImportResult {
    Added { profile: Box<Profile> },
    NeedsConsent { preview: Preview },
}

#[tauri::command]
pub async fn begin_profile_import(engine: Eng<'_>, pending: State<'_, Pending<ProfileConsent>>, input: String, name: Option<String>) -> R<ImportResult> {
    Ok(match engine.begin_profile_import(&input, name.filter(|n| !n.trim().is_empty())).await? {
        ProfileImport::Added(profile) => ImportResult::Added { profile: Box::new(profile) },
        ProfileImport::NeedsConsent(import) => ImportResult::NeedsConsent { preview: pending.preview(import) },
    })
}

#[tauri::command]
pub async fn finish_profile_import(engine: Eng<'_>, pending: State<'_, Pending<ProfileConsent>>, id: String, allow_authorities: bool) -> R<Profile> {
    let import = pending.take(&id)?;
    engine.finish_profile_import(import, allow_authorities).await
}

#[tauri::command]
pub fn cancel_profile_import(pending: State<'_, Pending<ProfileConsent>>, id: String) {
    let _ = pending.take(&id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_preview_can_be_consumed_once() {
        let pending = Pending::default();
        let stale = pending.put("first draft");
        let current = pending.put("second draft");
        assert!(pending.take(&stale).is_err());
        assert_eq!(pending.take(&current).unwrap(), "second draft");
        assert!(pending.take(&current).is_err());
    }
}
