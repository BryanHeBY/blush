//! Reads host and SSH connection facts from the current input-round snapshot.

use brush_interactive::session::InputRoundSnapshot;
use mlua::{Lua, Table};

pub(super) struct Connection<'a> {
    round: Option<&'a InputRoundSnapshot>,
}

impl<'a> Connection<'a> {
    pub(super) fn new(round: Option<&'a InputRoundSnapshot>) -> Self {
        Self { round }
    }

    fn env(&self, name: &str) -> Option<&'a str> {
        self.round?
            .env(name)
            .filter(|value| !value.trim().is_empty())
    }

    pub(super) fn is_ssh(&self) -> bool {
        ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|name| self.env(name).is_some())
    }

    pub(super) fn hostname(&self) -> Option<&'a str> {
        self.env("HOSTNAME").or_else(|| self.env("COMPUTERNAME"))
    }

    pub(super) fn to_lua(&self, lua: &Lua) -> mlua::Result<Table> {
        let table = lua.create_table()?;
        table.set("hostname", self.hostname())?;
        if !self.is_ssh() {
            table.set("transport", "local")?;
            return Ok(table);
        }

        table.set("transport", "ssh")?;
        let ssh = lua.create_table()?;
        ssh.set("tty", self.env("SSH_TTY"))?;
        let connection = self.env("SSH_CONNECTION").and_then(connection_fields);
        let (client, server) = match connection {
            Some((client, client_port, server, server_port)) => (
                Some((client, client_port)),
                Some((Some(server), server_port)),
            ),
            None => match self.env("SSH_CLIENT").and_then(client_fields) {
                Some((client, client_port, server_port)) => {
                    (Some((client, client_port)), Some((None, server_port)))
                }
                None => (None, None),
            },
        };
        if let Some((address, port)) = client {
            ssh.set("client", endpoint(lua, Some(address), port)?)?;
        }
        if let Some((address, port)) = server {
            ssh.set("server", endpoint(lua, address, port)?)?;
        }
        table.set("ssh", ssh)?;
        Ok(table)
    }
}

fn endpoint(lua: &Lua, address: Option<&str>, port: u16) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("address", address)?;
    table.set("port", port)?;
    Ok(table)
}

fn connection_fields(value: &str) -> Option<(&str, u16, &str, u16)> {
    let mut fields = value.split_ascii_whitespace();
    let result = (
        fields.next()?,
        fields.next()?.parse().ok()?,
        fields.next()?,
        fields.next()?.parse().ok()?,
    );
    fields.next().is_none().then_some(result)
}

fn client_fields(value: &str) -> Option<(&str, u16, u16)> {
    let mut fields = value.split_ascii_whitespace();
    let result = (
        fields.next()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    );
    fields.next().is_none().then_some(result)
}
