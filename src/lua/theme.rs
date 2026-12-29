//! Validates Lua theme operations and publishes their Rust-owned snapshots.

use std::sync::{Arc, Mutex};

use brush_interactive::theme::{Color, StylePatch, UiTheme};
use mlua::{Lua, MultiValue, Table, Value};

use super::State;
use crate::cli::Backend;

const BACKGROUND: &str = "input.background";
const CONTINUATION: &str = "prompt.continuation";
const DEFAULT_INPUT_BACKGROUND: Color = Color::Rgb(0x2b, 0x2f, 0x40);
const DEFAULT_PROMPT_HEADER_BACKGROUND: Color = Color::Rgb(0x36, 0x3a, 0x50);
const COLORS: &[(&str, Color)] = &[
    ("default", Color::Default),
    ("black", Color::Black),
    ("red", Color::Red),
    ("green", Color::Green),
    ("yellow", Color::Yellow),
    ("blue", Color::Blue),
    ("magenta", Color::Magenta),
    ("cyan", Color::Cyan),
    ("white", Color::White),
    ("bright_black", Color::DarkGray),
    ("bright_red", Color::LightRed),
    ("bright_green", Color::LightGreen),
    ("bright_yellow", Color::LightYellow),
    ("bright_blue", Color::LightBlue),
    ("bright_magenta", Color::LightMagenta),
    ("bright_cyan", Color::LightCyan),
    ("bright_white", Color::LightGray),
];

pub(super) fn install(lua: &Lua, ui: &Table, state: &Arc<Mutex<State>>) -> mlua::Result<()> {
    let api = lua.create_table()?;
    let owner = state.clone();
    api.set(
        "set",
        lua.create_function(move |_, theme: Table| {
            let mut next = UiTheme::default();
            apply(&mut next, "", Value::Table(theme))?;
            publish(&owner, next);
            Ok(())
        })?,
    )?;

    let owner = state.clone();
    api.set(
        "patch",
        lua.create_function(move |_, args: MultiValue| {
            let mut args = args.into_iter();
            let (path, patch) = match (args.next(), args.next(), args.next()) {
                (Some(Value::Table(table)), None, None) => (String::new(), Value::Table(table)),
                (Some(Value::String(path)), Some(value), None) if !path.as_bytes().is_empty() => {
                    (path.to_str()?.to_owned(), value)
                }
                _ => {
                    return Err(mlua::Error::runtime(
                        "theme.patch expects a table or a path and a value",
                    ));
                }
            };
            let mut next = current(&owner);
            apply(&mut next, &path, patch)?;
            publish(&owner, next);
            Ok(())
        })?,
    )?;

    let owner = state.clone();
    api.set(
        "reset",
        lua.create_function(move |_, path: Option<String>| {
            let mut next = current(&owner);
            reset(&mut next, path.as_deref().unwrap_or(""))?;
            publish(&owner, next);
            Ok(())
        })?,
    )?;

    for (name, overrides) in [("get", false), ("overrides", true)] {
        let owner = state.clone();
        api.set(
            name,
            lua.create_function(move |lua, path: Option<String>| {
                let theme = {
                    let state = owner.lock().expect("Lua session state");
                    state.active_theme.as_ref().unwrap_or(&state.theme).clone()
                };
                read(lua, &theme, path.as_deref().unwrap_or(""), overrides)
            })?,
        )?;
    }

    let owner = state.clone();
    api.set(
        "describe",
        lua.create_function(move |lua, ()| {
            let (backend, color) = {
                let state = owner.lock().expect("Lua session state");
                (state.backend, state.color)
            };
            let result = lua.create_table()?;
            for (path, vt) in UiTheme::roles() {
                let role = lua.create_table()?;
                let supported = color
                    && match backend {
                        Backend::Reedline => cfg!(any(unix, windows)),
                        Backend::Vt => cfg!(unix) && vt,
                        Backend::Basic | Backend::Minimal => false,
                    };
                role.set("supported", supported)?;
                if path == BACKGROUND {
                    role.set("type", "color")?;
                } else {
                    role.set("type", "style")?;
                    let schema = lua.create_table()?;
                    for (name, field) in fields(&mut StylePatch::default()) {
                        schema.set(
                            name,
                            match field {
                                Field::Color(_) => "color",
                                Field::Flag(_) => "boolean",
                            },
                        )?;
                    }
                    role.set("fields", schema)?;
                }
                result.set(path, role)?;
            }
            Ok(result)
        })?,
    )?;
    ui.set("theme", api)
}

fn current(state: &Mutex<State>) -> UiTheme {
    (*state.lock().expect("Lua session state").theme).clone()
}

pub(super) fn input_background(theme: &UiTheme) -> Color {
    theme
        .overrides(BACKGROUND)
        .bg
        .unwrap_or(DEFAULT_INPUT_BACKGROUND)
}

pub(super) fn prompt_header_background(theme: &UiTheme) -> Color {
    if let Some(background) = theme.overrides("prompt.left").bg {
        return background;
    }
    let background = input_background(theme);
    if background == DEFAULT_INPUT_BACKGROUND {
        return DEFAULT_PROMPT_HEADER_BACKGROUND;
    }
    let Color::Rgb(r, g, b) = background else {
        // Named and indexed colors are resolved by the terminal's palette.
        return background;
    };
    let luma = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
    let target = if luma < 128_000 { 255 } else { 0 };
    let tint = |channel| ((91 * u16::from(channel) + 9 * target + 50) / 100) as u8;
    Color::Rgb(tint(r), tint(g), tint(b))
}

/// Resolve the Blush defaults when publishing to BrushX and keep Lua overrides separate.
pub(super) fn editor_theme(overrides: &Arc<UiTheme>) -> Arc<UiTheme> {
    let mut background = overrides.overrides(BACKGROUND);
    let mut continuation = overrides.overrides(CONTINUATION);
    if background.bg.is_some() && continuation.bg.is_some() {
        return overrides.clone();
    }
    let input_color = input_background(overrides);
    background.bg = Some(input_color);
    continuation.bg.get_or_insert(input_color);
    let mut theme = (**overrides).clone();
    theme.set(BACKGROUND, Some(background));
    theme.set(CONTINUATION, Some(continuation));
    Arc::new(theme)
}

fn publish(state: &Mutex<State>, theme: UiTheme) {
    let theme = Arc::new(theme);
    let mut state = state.lock().expect("Lua session state");
    if let Some(live) = state.live.as_ref().and_then(std::sync::Weak::upgrade) {
        live.extensions.set_theme(editor_theme(&theme));
    }
    state.theme = theme;
}

enum Field<'a> {
    Color(&'a mut Option<Color>),
    Flag(&'a mut Option<bool>),
}

fn fields(style: &mut StylePatch) -> [(&'static str, Field<'_>); 8] {
    [
        ("fg", Field::Color(&mut style.fg)),
        ("bg", Field::Color(&mut style.bg)),
        ("bold", Field::Flag(&mut style.bold)),
        ("dim", Field::Flag(&mut style.dim)),
        ("italic", Field::Flag(&mut style.italic)),
        ("underline", Field::Flag(&mut style.underline)),
        ("reverse", Field::Flag(&mut style.reverse)),
        ("strikethrough", Field::Flag(&mut style.strikethrough)),
    ]
}

fn field<'a>(style: &'a mut StylePatch, name: &str) -> Option<Field<'a>> {
    fields(style)
        .into_iter()
        .find_map(|(key, field)| (key == name).then_some(field))
}

fn set_field(field: Field<'_>, value: Value) -> mlua::Result<()> {
    match (field, value) {
        (Field::Color(color), value) => *color = Some(parse_color(value)?),
        (Field::Flag(flag), Value::Boolean(value)) => *flag = Some(value),
        (Field::Flag(_), _) => {
            return Err(mlua::Error::runtime("theme attribute expects a boolean"));
        }
    }
    Ok(())
}

fn color_channel(value: Value) -> mlua::Result<u8> {
    if let Value::Integer(value) = value
        && let Ok(channel) = u8::try_from(value)
    {
        return Ok(channel);
    }
    Err(mlua::Error::runtime(
        "theme color channels and indices must be integers from 0 to 255",
    ))
}

fn parse_color(value: Value) -> mlua::Result<Color> {
    if let Value::String(name) = value {
        let name = name.to_str()?;
        if let Some(hex) = name.strip_prefix('#')
            && hex.len() == 6
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
            && let Ok(rgb) = u32::from_str_radix(hex, 16)
        {
            let [_, r, g, b] = rgb.to_be_bytes();
            return Ok(Color::Rgb(r, g, b));
        }
        return COLORS
            .iter()
            .find_map(|(key, color)| (*key == name.as_ref()).then_some(*color))
            .ok_or_else(|| mlua::Error::runtime("theme color expects a named color or #RRGGBB"));
    }
    if let Value::Table(rgb) = value {
        for pair in rgb.pairs::<Value, Value>() {
            let (key, _) = pair?;
            if !matches!(key, Value::String(name) if matches!(name.to_str()?.as_ref(), "r" | "g" | "b"))
            {
                return Err(mlua::Error::runtime("theme RGB table accepts r, g and b"));
            }
        }
        return Ok(Color::Rgb(
            color_channel(rgb.raw_get("r")?)?,
            color_channel(rgb.raw_get("g")?)?,
            color_channel(rgb.raw_get("b")?)?,
        ));
    }
    color_channel(value).map(Color::Fixed)
}

fn color_value(lua: &Lua, color: Color) -> mlua::Result<Value> {
    let name = match color {
        Color::Fixed(index) => return Ok(Value::Integer(i64::from(index))),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Purple => "magenta".to_owned(),
        Color::LightPurple => "bright_magenta".to_owned(),
        named => COLORS
            .iter()
            .find(|(_, color)| *color == named)
            .map_or("default", |(name, _)| name)
            .to_string(),
    };
    Ok(Value::String(lua.create_string(name)?))
}

fn child_of(path: &str, parent: &str) -> bool {
    parent.is_empty()
        || path
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with('.'))
}

fn missing(path: &str) -> mlua::Error {
    mlua::Error::runtime(format!("unknown theme path {path:?}"))
}

fn property(path: &str) -> Option<(&str, &str)> {
    let (role, name) = path.rsplit_once('.')?;
    (role != BACKGROUND && UiTheme::roles().any(|(key, _)| key == role)).then_some((role, name))
}

pub(super) fn apply_style_fields(
    style: &mut StylePatch,
    table: Table,
    path: &str,
) -> mlua::Result<()> {
    for pair in table.pairs::<String, Value>() {
        let (key, value) = pair?;
        let attr = field(style, &key).ok_or_else(|| missing(&format!("{path}.{key}")))?;
        set_field(attr, value)?;
    }
    Ok(())
}

fn apply(theme: &mut UiTheme, path: &str, value: Value) -> mlua::Result<()> {
    let mut patch = theme.overrides(path);
    if path == BACKGROUND {
        patch.bg = Some(parse_color(value)?);
    } else if UiTheme::roles().any(|(role, _)| role == path) {
        let Value::Table(table) = value else {
            return Err(mlua::Error::runtime(format!(
                "theme role {path:?} expects a style table"
            )));
        };
        apply_style_fields(&mut patch, table, path)?;
    } else if let Some((role, name)) = property(path) {
        let mut patch = theme.overrides(role);
        set_field(field(&mut patch, name).ok_or_else(|| missing(path))?, value)?;
        theme.set(role, Some(patch));
        return Ok(());
    } else {
        if !UiTheme::roles().any(|(role, _)| child_of(role, path)) {
            return Err(missing(path));
        }
        let Value::Table(table) = value else {
            return Err(mlua::Error::runtime(format!(
                "theme group {path:?} expects a table"
            )));
        };
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            let Value::String(name) = key else {
                return Err(mlua::Error::runtime("theme keys must be strings"));
            };
            let name = name.to_str()?;
            if name.is_empty() || name.contains('.') {
                return Err(missing(name.as_ref()));
            }
            let child = if path.is_empty() {
                name.to_owned()
            } else {
                format!("{path}.{name}")
            };
            apply(theme, &child, value)?;
        }
        return Ok(());
    }
    theme.set(path, Some(patch));
    Ok(())
}

fn reset(theme: &mut UiTheme, path: &str) -> mlua::Result<()> {
    if let Some((role, name)) = property(path) {
        let mut patch = theme.overrides(role);
        match field(&mut patch, name).ok_or_else(|| missing(path))? {
            Field::Color(color) => *color = None,
            Field::Flag(flag) => *flag = None,
        }
        theme.set(role, Some(patch));
        return Ok(());
    }
    let mut found = false;
    for (role, _) in UiTheme::roles().filter(|(role, _)| *role == path || child_of(role, path)) {
        theme.set(role, None);
        found = true;
    }
    if found { Ok(()) } else { Err(missing(path)) }
}

fn field_value(lua: &Lua, field: Field<'_>) -> mlua::Result<Value> {
    match field {
        Field::Color(color) => color.map_or(Ok(Value::Nil), |color| color_value(lua, color)),
        Field::Flag(flag) => Ok(flag.map_or(Value::Nil, Value::Boolean)),
    }
}

fn read(lua: &Lua, theme: &UiTheme, path: &str, overrides: bool) -> mlua::Result<Value> {
    let style = |role: &str| {
        if overrides {
            theme.overrides(role)
        } else {
            let mut style = theme.get(role).unwrap_or_default();
            if role == BACKGROUND {
                style.bg = Some(input_background(theme));
            } else if role == CONTINUATION {
                style.bg.get_or_insert_with(|| input_background(theme));
            }
            style
        }
    };
    let value = |role: &str| -> mlua::Result<Value> {
        let mut style = style(role);
        if role == BACKGROUND {
            return field_value(lua, Field::Color(&mut style.bg));
        }
        let result = lua.create_table()?;
        for (name, field) in fields(&mut style) {
            result.set(name, field_value(lua, field)?)?;
        }
        Ok(Value::Table(result))
    };

    if UiTheme::roles().any(|(role, _)| role == path) {
        return value(path);
    }
    if let Some((role, name)) = property(path) {
        return field_value(
            lua,
            field(&mut style(role), name).ok_or_else(|| missing(path))?,
        );
    }
    let root = lua.create_table()?;
    let mut found = false;
    for (role, _) in UiTheme::roles().filter(|(role, _)| child_of(role, path)) {
        found = true;
        if overrides && theme.overrides(role) == StylePatch::default() {
            continue;
        }
        let relative = role[path.len()..].trim_start_matches('.');
        let mut target = root.clone();
        let mut parts = relative.split('.').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                target.set(part, value(role)?)?;
            } else {
                target = match target.get::<Option<Table>>(part)? {
                    Some(table) => table,
                    None => {
                        let table = lua.create_table()?;
                        target.set(part, table.clone())?;
                        table
                    }
                };
            }
        }
    }
    if found {
        Ok(Value::Table(root))
    } else {
        Err(missing(path))
    }
}
