//! Keep declaration order and TOML trivia, but let aero-config resolve inherited keys.
use std::collections::{BTreeMap, BTreeSet};

use aero_config::{KeyMappingConfig, ParseOptions, TargetProfile, format_canonical_key_id};
use toml_edit::{Array, DocumentMut, Item, Key, Table, TableLike, Value};

pub(super) fn at<'a>(doc: &'a DocumentMut, path: &[&str]) -> Option<&'a Item> {
    path.iter()
        .try_fold(doc.as_item(), |item, key| item.get(*key))
}

pub(super) fn table_mut<'a>(
    doc: &'a mut DocumentMut,
    path: &[&str],
) -> Result<&'a mut dyn TableLike, String> {
    let mut item = doc.as_item_mut();
    for (i, key) in path.iter().enumerate() {
        let parent = item
            .as_table_like_mut()
            .ok_or_else(|| format!("{} is not a table", path[..i].join(".")))?;
        if !parent.contains_key(key) {
            let mut child = Table::new();
            child.set_implicit(i + 1 < path.len());
            parent.insert(key, Item::Table(child));
        }
        item = parent
            .get_mut(key)
            .ok_or_else(|| format!("Cannot edit {key}"))?;
    }
    item.as_table_like_mut()
        .ok_or_else(|| format!("{} is not a table", path.join(".")))
}

pub(super) fn set(
    doc: &mut DocumentMut,
    path: &[&str],
    key: &str,
    mut value: Value,
) -> Result<(), String> {
    let table = table_mut(doc, path)?;
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *value.decor_mut() = old.decor().clone();
        *old = value;
    } else {
        table.insert(key, Item::Value(value));
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Binding {
    pub key: String,
    pub value: Value,
    pub inherited: bool,
    source_key: Key,
    // An explicit binding can shadow a differently spelled inherited chord.
    shadow: Option<String>,
}

impl Binding {
    pub fn action(&self) -> &str {
        self.value
            .as_str()
            .or_else(|| self.value.as_array()?.get(0)?.as_str())
            .unwrap_or("")
            .trim()
    }
}

pub(super) struct Model {
    profile: TargetProfile,
    pub mapping: KeyMappingConfig,
    pub modes: BTreeMap<String, Vec<Binding>>,
    labels: BTreeMap<String, String>,
}

impl Model {
    pub fn workspace(&self, id: &str) -> String {
        self.labels
            .get(id)
            .map_or_else(|| id.to_owned(), |label| format!("[{id}] {label}"))
    }

    pub fn id(&self, profile: TargetProfile, key: &str) -> Result<String, String> {
        let (mods, logical, physical) = self.mapping.resolve_binding_key(key)?;
        let code = if profile.is_linux() && !self.mapping.use_physical_preset {
            logical.unwrap_or(physical)
        } else {
            physical
        };
        Ok(format_canonical_key_id(mods, code))
    }

    pub fn rows(&self, mode: &str) -> &[Binding] {
        self.modes.get(mode).map_or(&[], Vec::as_slice)
    }

    fn projection(doc: &DocumentMut, scope: &[&str]) -> DocumentMut {
        // Parse up to this scope, including its unbinds and key mapping, but before
        // applying its bindings. This exposes shadows even for alias/preset changes.
        let mut projected = doc.clone();
        if scope == ["os", "linux"] {
            if let Some(linux) = projected
                .get_mut("os")
                .and_then(|os| os.get_mut("linux"))
                .and_then(Item::as_table_like_mut)
            {
                for child in ["x11", "wayland", "gnome", "kde"] {
                    linux.remove(child);
                }
            }
        } else if scope == ["os", "linux", "wayland"]
            && let Some(linux) = projected
                .get_mut("os")
                .and_then(|os| os.get_mut("linux"))
                .and_then(Item::as_table_like_mut)
        {
            linux.remove("gnome");
            linux.remove("kde");
        }
        let mode_path = [scope, &["mode"]].concat();
        if let Some(modes) = mode_path
            .iter()
            .try_fold(projected.as_item_mut(), |v, k| v.get_mut(*k))
            .and_then(Item::as_table_like_mut)
        {
            for (_, mode) in modes.iter_mut() {
                if let Some(mode) = mode.as_table_like_mut() {
                    mode.remove("binding");
                }
            }
        }
        projected
    }

    pub fn load(doc: &DocumentMut, scope: &[&str], profile: TargetProfile) -> Self {
        // The shared editor reads the complete host chain, but edits its
        // effective rows as peers. Never write a scoped unbind from this view.
        let shared = scope.is_empty();
        let layer: &[&str] = if shared {
            match profile {
                TargetProfile::MacOs => &["os", "macos"],
                TargetProfile::Windows => &["os", "windows"],
                TargetProfile::LinuxX11 => &["os", "linux", "x11"],
                TargetProfile::LinuxGnome => &["os", "linux", "gnome"],
                TargetProfile::LinuxKde => &["os", "linux", "kde"],
            }
        } else {
            scope
        };
        let source = if shared {
            doc.to_string()
        } else {
            Self::projection(doc, scope).to_string()
        };
        let parsed = aero_config::parse_config_str(
            &source,
            &ParseOptions {
                active_profile: profile,
                ..ParseOptions::default()
            },
        );
        Self::from_layers(doc, layer, profile, parsed.active_config(), shared)
    }

    fn from_layers(
        doc: &DocumentMut,
        scope: &[&str],
        profile: TargetProfile,
        config: &aero_config::SynthesizedConfig,
        shared: bool,
    ) -> Self {
        let mut model = Self {
            mapping: config.key_mapping.clone(),
            labels: config.workspace_labels.clone(),
            profile,
            modes: BTreeMap::new(),
        };
        let mut layers: Vec<&[&str]> = vec![&[]];
        if scope.starts_with(&["os", "linux"]) && scope.len() > 2 {
            layers.push(&["os", "linux"]);
            if matches!(scope[2], "gnome" | "kde") {
                layers.push(&["os", "linux", "wayland"]);
            }
        }
        if !scope.is_empty() {
            layers.push(scope);
        }
        let mut positions: BTreeMap<(String, String), usize> = BTreeMap::new();
        for layer in layers {
            let Some(declarations) = at(doc, layer)
                .and_then(|v| v.get("mode"))
                .and_then(Item::as_table_like)
            else {
                continue;
            };
            for (name, mode) in declarations.iter() {
                model.modes.entry(name.into()).or_default();
                let Some(table) = mode.get("binding").and_then(Item::as_table_like) else {
                    continue;
                };
                for (key, item) in table.iter() {
                    let Some(value) = item.as_value() else {
                        continue;
                    };
                    let resolved = shared || layer != scope;
                    let id = model.id(profile, key).ok();
                    if resolved
                        && id
                            .as_ref()
                            .and_then(|id| config.modes.get(name)?.bindings.get(id))
                            .is_none_or(|b| b.description_with_key_notation != key)
                    {
                        continue;
                    }
                    let rows = model.modes.entry(name.into()).or_default();
                    let prior = id.and_then(|id| {
                        let pos = (name.to_owned(), id);
                        if resolved {
                            Some(*positions.entry(pos).or_insert(rows.len()))
                        } else {
                            positions.remove(&pos)
                        }
                    });
                    let mut row = Binding {
                        key: key.into(),
                        source_key: table.key(key).cloned().unwrap_or_else(|| Key::new(key)),
                        value: value.clone(),
                        inherited: !shared && resolved,
                        shadow: None,
                    };
                    if let Some(i) = prior.filter(|i| *i < rows.len()) {
                        if !resolved {
                            row.shadow = Some(rows[i].key.clone());
                        }
                        rows[i] = row;
                    } else {
                        rows.push(row);
                    }
                }
            }
        }
        model
    }

    /// Both the recorder and the TOML editor operate on the same effective
    /// mode. Only edited chords leave this scratch document: omitted root
    /// bindings may simply be hidden by an unbind or clear on this host.
    pub fn edit_bindings(
        &self,
        doc: &mut DocumentMut,
        mode: &str,
        edit: impl FnOnce(&mut DocumentMut) -> Result<(), String>,
    ) -> Result<(), String> {
        let path = ["mode", mode, "binding"];
        let mut edited = DocumentMut::new();
        let mut table = Table::new();
        for row in self.rows(mode) {
            table.insert_formatted(&row.source_key, Item::Value(row.value.clone()));
        }
        table_mut(&mut edited, &["mode", mode])?.insert("binding", Item::Table(table));
        edit(&mut edited)?;
        let new = at(&edited, &path)
            .and_then(Item::as_table_like)
            .ok_or("Missing bindings")?;
        let old: BTreeMap<_, _> = self
            .rows(mode)
            .iter()
            .map(|r| (r.key.as_str(), &r.value))
            .collect();
        let removed = self
            .rows(mode)
            .iter()
            .filter(|r| !new.contains_key(&r.key))
            .collect::<Vec<_>>();
        let changed = new
            .iter()
            .filter(|(key, value)| {
                old.get(key)
                    .is_none_or(|v| v.to_string() != value.to_string())
            })
            .collect::<Vec<_>>();
        if removed.is_empty() && changed.is_empty() {
            return Ok(());
        }

        let mut base = DocumentMut::new();
        if let Some(mapping) = doc.get("key-mapping") {
            base.insert("key-mapping", mapping.clone());
        }
        let root = Self::load(&base, &[], self.profile);
        // The raw editor can introduce two different spellings of one
        // chord. Never silently collapse them into a single assignment.
        let mut seen = BTreeSet::new();
        for (key, _) in new.iter() {
            if !seen.insert(self.id(self.profile, key)?) {
                return Err(format!("{key} is already assigned"));
            }
        }
        let mut before = doc.clone();
        let mut draft = doc.clone();
        // A deleted platform-only key has no root diff. Give reconciliation
        // its old value in the comparison copy only, including for renames.
        for row in removed {
            let key = self.shared_key(&root, &row.key)?;
            let actual = self.root_key(doc, mode, &key)?;
            if let Some(actual) = actual {
                table_mut(&mut draft, &path)?.remove(&actual);
            } else {
                set(&mut before, &path, &key, row.value.clone())?;
            }
        }
        for (key, item) in changed {
            let value = item.as_value().ok_or("Invalid binding")?;
            let spelling = self.shared_key(&root, key)?;
            let existing = self.root_key(&draft, mode, &spelling)?;
            let target = existing.as_deref().unwrap_or(&spelling);
            if existing.is_some() {
                set(&mut draft, &path, target, value.clone())?;
            } else {
                if let Some(conflict) = root.root_key(&draft, mode, target)? {
                    return Err(format!("{key} conflicts with shared shortcut {conflict}"));
                }
                let table = table_mut(&mut draft, &path)?;
                table.insert(target, Item::Value(value.clone()));
                if let Some(source) = new.key(key)
                    && let Some(mut inserted) = table.key_mut(target)
                {
                    *inserted.leaf_decor_mut() = source.leaf_decor().clone();
                }
            }
            // An override can be edited back to the unchanged root value.
            // Force an addition in the comparison even in that case.
            table_mut(&mut before, &path)?.remove(target);
        }
        super::super::shared::reconcile(&before, &mut draft);
        *doc = draft;
        Ok(())
    }

    fn root_key(&self, doc: &DocumentMut, mode: &str, key: &str) -> Result<Option<String>, String> {
        let id = self.id(self.profile, key)?;
        Ok(at(doc, &["mode", mode, "binding"])
            .and_then(Item::as_table_like)
            .and_then(|table| {
                table
                    .iter()
                    .find(|(candidate, _)| self.id(self.profile, candidate).as_ref() == Ok(&id))
            })
            .map(|(candidate, _)| candidate.to_owned()))
    }

    fn shared_key(&self, root: &Self, key: &str) -> Result<String, String> {
        if root.mapping.resolve_binding_key(key).is_ok() {
            return Ok(key.to_owned());
        }
        // An alias declared only on this desktop cannot be copied to root.
        let (mods, logical, physical) = self.mapping.resolve_binding_key(key)?;
        Ok(format_canonical_key_id(mods, logical.unwrap_or(physical)))
    }
}

/// None for `new` means remove. An inherited edit writes only in the selected layer.
pub(super) fn change(
    doc: &mut DocumentMut,
    scope: &[&str],
    mode: &str,
    old: Option<&Binding>,
    new: Option<(&str, Value)>,
    same_chord: bool,
    overwrite_key: Option<&str>,
) -> Result<(), String> {
    let path = [scope, &["mode", mode]].concat();
    let bindings = [path.as_slice(), &["binding"]].concat();
    let mut draft = doc.clone();
    if let (Some(old), Some((key, value))) = (old, &new)
        && !old.inherited
        && old.key == *key
        && overwrite_key.is_none()
    {
        return set(doc, &bindings, key, value.clone());
    }
    let mut key_decor = None;
    if let Some(old) = old {
        if !old.inherited {
            let table = table_mut(&mut draft, &bindings)?;
            key_decor = table.key(&old.key).map(|k| k.leaf_decor().clone());
            table.remove(&old.key);
        }
        let unbind = if old.inherited {
            Some(old.key.as_str())
        } else {
            old.shadow.as_deref()
        };
        if !same_chord && let Some(key) = unbind {
            let table = table_mut(&mut draft, &path)?;
            if !table.contains_key("unbind") {
                table.insert("unbind", toml_edit::value(Array::new()));
            }
            let list = table
                .get_mut("unbind")
                .and_then(Item::as_array_mut)
                .ok_or("Expected an array of shortcuts in unbind")?;
            if !list.iter().any(|v| v.as_str() == Some(key)) {
                list.push(key);
            }
        }
    }
    if let Some(conflict_key) = overwrite_key {
        let table = table_mut(&mut draft, &bindings)?;
        table.remove(conflict_key);
    }
    if let Some((key, mut value)) = new {
        let table = table_mut(&mut draft, &bindings)?;
        if table.contains_key(key) {
            return Err(format!("{key} is already assigned"));
        }
        if old.is_some_and(|b| b.inherited) {
            value.decor_mut().clear();
        }
        table.insert(key, Item::Value(value));
        if let Some(decor) = key_decor
            && let Some(mut k) = table.key_mut(key)
        {
            *k.leaf_decor_mut() = decor;
        }
    }
    *doc = draft;
    Ok(())
}
