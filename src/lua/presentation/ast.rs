//! Projects Brush's typed AST into a stable tree for Lua presentation callbacks.

use brush_interactive::presentation::ast;
use mlua::{Lua, Table};

pub(super) fn program(lua: &Lua, program: &ast::Program) -> mlua::Result<Table> {
    let root = node(lua, "program", program)?;
    root.set(
        "children",
        sequence(
            lua,
            program
                .complete_commands
                .iter()
                .map(|list| compound_list(lua, list)),
        )?,
    )?;
    Ok(root)
}

fn sequence(
    lua: &Lua,
    values: impl IntoIterator<Item = mlua::Result<Table>>,
) -> mlua::Result<Table> {
    lua.create_sequence_from(values.into_iter().collect::<mlua::Result<Vec<_>>>()?)
}

fn node(lua: &Lua, kind: &str, location: &impl ast::SourceLocation) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("kind", kind)?;
    if let Some(span) = location.location() {
        table.set("start", span.start.byte_offset)?;
        table.set("stop", span.end.byte_offset)?;
    }
    Ok(table)
}

fn compound_list(lua: &Lua, list: &ast::CompoundList) -> mlua::Result<Table> {
    let table = node(lua, "list", list)?;
    table.set(
        "children",
        sequence(
            lua,
            list.0.iter().map(|item| {
                let row = node(lua, "and_or", &item.0)?;
                row.set(
                    "background",
                    matches!(item.1, ast::SeparatorOperator::Async),
                )?;
                row.set(
                    "children",
                    sequence(
                        lua,
                        item.0.iter().enumerate().map(|(index, (operator, pipe))| {
                            let row = node(lua, "pipeline", pipe)?;
                            if index > 0 {
                                row.set(
                                    "operator",
                                    match operator {
                                        ast::PipelineOperator::And => "and",
                                        ast::PipelineOperator::Or => "or",
                                    },
                                )?;
                            }
                            row.set("negated", pipe.bang)?;
                            row.set(
                                "children",
                                sequence(lua, pipe.seq.iter().map(|cmd| command(lua, cmd)))?,
                            )?;
                            Ok(row)
                        }),
                    )?,
                )?;
                Ok(row)
            }),
        )?,
    )?;
    Ok(table)
}

fn command(lua: &Lua, command: &ast::Command) -> mlua::Result<Table> {
    match command {
        ast::Command::Simple(named) => {
            let table = node(lua, "command", command)?;
            let mut children = Vec::new();
            if let Some(prefix) = &named.prefix {
                for item in &prefix.0 {
                    children.push(item_node(lua, item)?);
                }
            }
            if let Some(name) = &named.word_or_name {
                table.set("name", name.value.as_str())?;
                children.push(word(lua, "command_name", name)?);
            }
            if let Some(suffix) = &named.suffix {
                for item in &suffix.0 {
                    children.push(item_node(lua, item)?);
                }
            }
            table.set("children", lua.create_sequence_from(children)?)?;
            Ok(table)
        }
        ast::Command::Compound(body, redirects) => compound(lua, body, redirects.as_ref()),
        ast::Command::Function(function) => {
            let table = node(lua, "function", command)?;
            table.set("name", function.fname.value.as_str())?;
            table.set(
                "children",
                lua.create_sequence_from([compound(
                    lua,
                    &function.body.0,
                    function.body.1.as_ref(),
                )?])?,
            )?;
            Ok(table)
        }
    }
}

fn word(lua: &Lua, kind: &str, word: &ast::Word) -> mlua::Result<Table> {
    let table = node(lua, kind, word)?;
    table.set("value", word.value.as_str())?;
    Ok(table)
}

fn item_node(lua: &Lua, item: &ast::CommandPrefixOrSuffixItem) -> mlua::Result<Table> {
    match item {
        ast::CommandPrefixOrSuffixItem::Word(value) => word(lua, "word", value),
        ast::CommandPrefixOrSuffixItem::AssignmentWord(_, value) => word(lua, "assignment", value),
        ast::CommandPrefixOrSuffixItem::IoRedirect(value) => node(lua, "redirect", value),
        ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, value) => {
            let table = node(lua, "process_substitution", item)?;
            table.set(
                "children",
                lua.create_sequence_from([compound_list(lua, &value.list)?])?,
            )?;
            Ok(table)
        }
    }
}

fn compound(
    lua: &Lua,
    body: &ast::CompoundCommand,
    redirects: Option<&ast::RedirectList>,
) -> mlua::Result<Table> {
    use ast::CompoundCommand as C;
    let kind = match body {
        C::Arithmetic(_) => "arithmetic",
        C::ArithmeticForClause(_) => "arithmetic_for",
        C::BraceGroup(_) => "brace_group",
        C::Subshell(_) => "subshell",
        C::ForClause(_) => "for",
        C::CaseClause(_) => "case",
        C::IfClause(_) => "if",
        C::WhileClause(_) => "while",
        C::UntilClause(_) => "until",
        C::Coprocess(_) => "coprocess",
        C::ExtendedTest(_) => "extended_test",
    };
    let table = node(lua, kind, body)?;
    let mut children = Vec::new();
    match body {
        C::BraceGroup(value) => children.push(compound_list(lua, &value.list)?),
        C::Subshell(value) => children.push(compound_list(lua, &value.list)?),
        C::ForClause(value) => {
            table.set("name", value.variable_name.as_str())?;
            for value in value.values.iter().flatten() {
                children.push(word(lua, "word", value)?);
            }
            children.push(compound_list(lua, &value.body.list)?);
        }
        C::ArithmeticForClause(value) => children.push(compound_list(lua, &value.body.list)?),
        C::CaseClause(value) => {
            children.push(word(lua, "word", &value.value)?);
            for arm in &value.cases {
                let row = node(lua, "case_arm", arm)?;
                let mut parts = arm
                    .patterns
                    .iter()
                    .map(|pattern| word(lua, "pattern", pattern))
                    .collect::<mlua::Result<Vec<_>>>()?;
                if let Some(commands) = &arm.cmd {
                    parts.push(compound_list(lua, commands)?);
                }
                row.set("children", lua.create_sequence_from(parts)?)?;
                children.push(row);
            }
        }
        C::IfClause(value) => {
            children.push(compound_list(lua, &value.condition)?);
            children.push(compound_list(lua, &value.then)?);
            for branch in value.elses.iter().flatten() {
                if let Some(condition) = &branch.condition {
                    children.push(compound_list(lua, condition)?);
                }
                children.push(compound_list(lua, &branch.body)?);
            }
        }
        C::WhileClause(value) | C::UntilClause(value) => {
            children.push(compound_list(lua, &value.0)?);
            children.push(compound_list(lua, &value.1.list)?);
        }
        C::Coprocess(value) => children.push(command(lua, &value.body)?),
        C::Arithmetic(_) | C::ExtendedTest(_) => {}
    }
    if let Some(redirects) = redirects {
        for redirect in &redirects.0 {
            children.push(node(lua, "redirect", redirect)?);
        }
    }
    table.set("children", lua.create_sequence_from(children)?)?;
    Ok(table)
}
