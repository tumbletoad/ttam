use super::{CONFIG_MAX_BYTES, FileSettings, TOO_LARGE};
use anyhow::{Context, Result, bail};

/// A new value for one key of the configuration file.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingValue {
    Bool(bool),
    Integer(i64),
    /// Written as an integer when it is a whole number.
    Float(f64),
    Text(String),
    List(Vec<String>),
}

impl SettingValue {
    fn to_toml(&self) -> toml_edit::Value {
        match self {
            Self::Bool(value) => (*value).into(),
            Self::Integer(value) => (*value).into(),
            Self::Float(value) if value.fract() == 0.0 && value.abs() < 1e15 => {
                (*value as i64).into()
            }
            Self::Float(value) => (*value).into(),
            Self::Text(value) => value.as_str().into(),
            Self::List(items) => {
                toml_edit::Value::Array(items.iter().map(String::as_str).collect())
            }
        }
    }
}

/// Set or remove (`None`) one key in a configuration file's text and return
/// the new text and checked values. `key` is the dotted path, for example
/// `layout.two_columns_width`. Comments, key order and formatting elsewhere
/// are kept. A missing table is created. A removed key takes the comment
/// lines directly above it along. Comments further up, apart from it by a
/// blank line, stay in the file. The result is checked with the loader's
/// rules, and their error is returned when it would not load.
pub fn edit_config_text(
    text: &str,
    key: &str,
    value: Option<&SettingValue>,
) -> Result<(String, FileSettings)> {
    use toml_edit::{DocumentMut, Item, TableLike, Value};
    if text.len() > CONFIG_MAX_BYTES {
        bail!(TOO_LARGE);
    }
    let mut doc: DocumentMut = text.parse().context("Invalid TTAM configuration")?;
    let parts: Vec<&str> = key.split('.').collect();
    let Some((name, tables)) = parts.split_last() else {
        bail!("empty key");
    };
    let mut table: Option<&mut dyn TableLike> = Some(doc.as_table_mut());
    for part in tables {
        let Some(current) = table.take() else { break };
        if value.is_none() && current.get(part).is_none() {
            // Nothing to remove.
            break;
        }
        let item = current.entry(part).or_insert(toml_edit::table());
        table = Some(
            item.as_table_like_mut()
                .with_context(|| format!("{part} is not a table"))?,
        );
    }
    let mut removed = false;
    // Comments above a removed key that are not about it, to put back.
    let mut orphans = None;
    if let Some(table) = table {
        match value {
            None => {
                let kept = table
                    .key(name)
                    .and_then(|key| key.leaf_decor().prefix())
                    .and_then(|prefix| prefix.as_str())
                    .and_then(unrelated_comments);
                // The next key written in this table's body, which takes them.
                let next = table
                    .iter()
                    .skip_while(|(key, _)| key != name)
                    .skip(1)
                    .find(|(_, item)| {
                        !item.is_array_of_tables()
                            && !item.as_table().is_some_and(|table| !table.is_dotted())
                    })
                    .map(|(key, _)| key.to_owned());
                removed = table.remove(name).is_some();
                if let Some(kept) = kept {
                    match next.and_then(|next| table.key_mut(&next)) {
                        Some(mut key) => prepend(key.leaf_decor_mut(), &kept),
                        None => orphans = Some(kept),
                    }
                }
            }
            Some(value) => match (table.get_mut(name), value) {
                (Some(Item::Value(Value::Array(array))), SettingValue::List(items))
                    if array.len() == items.len() =>
                {
                    // Reorder in place, so a multi-line list keeps its layout.
                    for (index, item) in items.iter().enumerate() {
                        array.replace(index, item.as_str());
                    }
                }
                (Some(Item::Value(old)), _) => {
                    let decor = old.decor().clone();
                    *old = value.to_toml();
                    *old.decor_mut() = decor;
                }
                _ => {
                    table.insert(name, Item::Value(value.to_toml()));
                }
            },
        }
    }
    if let Some(kept) = orphans {
        // The key was its table's last: the comments go above the next table
        // header, or to the end of the file.
        match next_header(&mut doc, tables) {
            Some(header) => prepend(header.decor_mut(), &kept),
            None => {
                let trailing = doc.trailing().as_str().unwrap_or("").to_owned();
                doc.set_trailing(format!("{}\n{trailing}", kept.trim_end()));
            }
        }
    }
    if value.is_none() && !removed {
        return Ok((text.to_owned(), FileSettings::parse(text)?));
    }
    let new = doc.to_string();
    let values = FileSettings::parse(&new)?;
    // toml_edit ends each line with `\n`, and the file's first line says how it ends its own. A
    // line end within a string is part of a setting, which stays as it is.
    if text
        .split_once('\n')
        .is_some_and(|(first, _)| first.ends_with('\r'))
    {
        let windows = new.replace("\r\n", "\n").replace('\n', "\r\n");
        if FileSettings::parse(&windows)? == values {
            return Ok((windows, values));
        }
    }
    Ok((new, values))
}

/// The part of a removed key's prefix that is not about the key: the lines
/// above the comment lines that touch it. `None` when that holds no comment.
fn unrelated_comments(prefix: &str) -> Option<String> {
    let mut lines: Vec<&str> = prefix.split_inclusive('\n').collect();
    // The last piece is the key's own indentation.
    if lines.last().is_some_and(|line| !line.ends_with('\n')) {
        lines.pop();
    }
    while lines
        .last()
        .is_some_and(|line| line.trim_start().starts_with('#'))
    {
        lines.pop();
    }
    let kept = lines.concat();
    // A prefix holds only whitespace and comments.
    kept.contains('#').then_some(kept)
}

fn prepend(decor: &mut toml_edit::Decor, text: &str) {
    let old = decor
        .prefix()
        .and_then(|prefix| prefix.as_str())
        .unwrap_or("")
        .to_owned();
    // One blank line between them is enough.
    let text = if old.starts_with('\n') || old.starts_with("\r\n") {
        format!("{}\n", text.trim_end())
    } else {
        text.to_owned()
    };
    decor.set_prefix(format!("{text}{old}"));
}

/// The first table header written after the table at `path`. The root table
/// comes before every header.
fn next_header<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    path: &[&str],
) -> Option<&'a mut toml_edit::Table> {
    fn headers(
        table: &toml_edit::Table,
        path: &mut Vec<String>,
        out: &mut Vec<(isize, Vec<String>)>,
    ) {
        for (key, item) in table.iter() {
            if let Some(sub) = item.as_table() {
                path.push(key.to_owned());
                if !sub.is_implicit()
                    && !sub.is_dotted()
                    && let Some(position) = sub.position()
                {
                    out.push((position, path.clone()));
                }
                headers(sub, path, out);
                path.pop();
            }
        }
    }
    let mut all = Vec::new();
    headers(doc.as_table(), &mut Vec::new(), &mut all);
    let after = if path.is_empty() {
        isize::MIN
    } else {
        let mut table = doc.as_table();
        for part in path {
            table = table.get(part)?.as_table()?;
        }
        if table.is_implicit() || table.is_dotted() {
            return None;
        }
        table.position()?
    };
    let (_, next) = all
        .into_iter()
        .filter(|(position, _)| *position > after)
        .min_by_key(|(position, _)| *position)?;
    let mut table = doc.as_table_mut();
    for part in &next {
        table = table.get_mut(part)?.as_table_mut()?;
    }
    Some(table)
}
