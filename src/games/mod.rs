//! One adapter per supported game. To add a game: implement `Game` and list it in `ALL`.

mod enshrouded;

use crate::steam::Steam;
use serde::Serialize;
use std::path::PathBuf;

pub trait Game: Sync {
    fn app_id(&self) -> u32;
    /// Files whose change should trigger a reload. Called repeatedly, so files that appear
    /// later are picked up.
    fn files(&self, steam: &Steam) -> Vec<PathBuf>;
    fn load(&self, steam: &Steam) -> Result<Bindings, LoadError>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoadError {
    /// Shown to everyone who has the page open, so no paths: they contain account names and ids.
    pub message: String,
    /// Only printed on this PC.
    pub detail: String,
}

static ALL: &[&dyn Game] = &[&enshrouded::Enshrouded];

pub fn find(app_id: u32) -> Option<&'static dyn Game> {
    ALL.iter().copied().find(|g| g.app_id() == app_id)
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Bindings {
    pub profile: String,
    pub notes: Vec<String>,
    pub bindings: Vec<Binding>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Binding {
    pub group: String,
    pub section: String,
    pub id: String,
    pub label: String,
    /// Alternative key combinations; each is modifiers followed by the main key.
    pub combos: Vec<Vec<String>>,
    pub modality: String,
    pub toggle: bool,
    pub customized: bool,
    /// The game has a default for this action, but we don't know it.
    pub unknown: bool,
}
