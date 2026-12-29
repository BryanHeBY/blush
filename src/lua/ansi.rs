//! Registers ANSI string helpers for Lua prompts and other terminal text.

use brush_interactive::theme::StylePatch;
use mlua::{Lua, Table};
use nu_ansi_term::Style;

use super::theme::apply_style_fields;

pub(super) fn install(lua: &Lua) -> mlua::Result<()> {
    let module = lua.create_table()?;
    module.set("clear_to_eol", "\x1b[K")?;
    module.set(
        "paint",
        lua.create_function(|_, (text, fields): (String, Table)| {
            let mut patch = StylePatch::default();
            apply_style_fields(&mut patch, fields, "ANSI style")?;
            let style = patch.apply(Style::new());
            if text.is_empty() || style == Style::new() {
                return Ok(text);
            }
            Ok(style.paint(text).to_string())
        })?,
    )?;
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set("blush.ansi", module)
}
