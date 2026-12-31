//! Keep declaration order and TOML trivia, but let aero-config resolve inherited keys.
use std::collections::BTreeMap;

use aero_config::{KeyMappingConfig, ParseOptions, TargetProfile, format_canonical_key_id};
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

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

#[derive(Default)]
pub(super) struct Model {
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
        if scope.is_empty() {
            projected.remove("os");
        } else if scope == ["os", "linux"] {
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
        let parsed = aero_config::parse_config_str(
            &Self::projection(doc, scope).to_string(),
            &ParseOptions {
                active_profile: profile,
                ..ParseOptions::default()
            },
        );
        let config = parsed.active_config();
        let mut model = Self {
            mapping: config.key_mapping.clone(),
            labels: config.workspace_labels.clone(),
            ..Self::default()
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
                    let inherited = layer != scope;
                    let id = model.id(profile, key).ok();
                    if inherited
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
                        if inherited {
                            Some(*positions.entry(pos).or_insert(rows.len()))
                        } else {
                            positions.remove(&pos)
                        }
                    });
                    let mut row = Binding {
                        key: key.into(),
                        value: value.clone(),
                        inherited,
                        shadow: None,
                    };
                    if let Some(i) = prior.filter(|i| *i < rows.len()) {
                        if !inherited {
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
}

/// None for `new` means remove. An inherited edit writes only in the selected layer.
pub(super) fn change(
    doc: &mut DocumentMut,
    scope: &[&str],
    mode: &str,
    old: Option<&Binding>,
    new: Option<(&str, Value)>,
    same_chord: bool,
) -> Result<(), String> {
    let path = [scope, &["mode", mode]].concat();
    let bindings = [path.as_slice(), &["binding"]].concat();
    let mut draft = doc.clone();
    if let (Some(old), Some((key, value))) = (old, &new)
        && !old.inherited
        && old.key == *key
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
