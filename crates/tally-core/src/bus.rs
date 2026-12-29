use std::collections::HashMap;
use std::os::fd::OwnedFd;

use anyhow::{Context, Result};
use gio::glib::variant::Handle;
use gio::glib::{self, Variant};
use gio::prelude::*;
use gio::{BusType, Cancellable, DBusCallFlags, DBusConnection, UnixFDList};

const DEFAULT_TIMEOUT_MS: i32 = 30_000;
const NO_TIMEOUT_MS: i32 = i32::MAX;
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DAEMON: &str = "org.freedesktop.DBus";
const DAEMON_PATH: &str = "/org/freedesktop/DBus";
const REPLACE_WITHOUT_QUEUE: u32 = 0b110;
const NAME_OWNED: [u32; 2] = [1, 4];

pub type Options = HashMap<&'static str, Variant>;

pub fn system() -> Result<DBusConnection, glib::Error> {
    connect(BusType::System)
}

pub fn session() -> Result<DBusConnection, glib::Error> {
    connect(BusType::Session)
}

fn connect(kind: BusType) -> Result<DBusConnection, glib::Error> {
    let bus = gio::bus_get_sync(kind, Cancellable::NONE)?;
    bus.set_exit_on_close(false);
    Ok(bus)
}

pub fn error_name(error: &glib::Error) -> Option<String> {
    gio::DBusError::remote_error(error).map(Into::into)
}

pub fn own_name(bus: &DBusConnection, name: &str) -> Result<()> {
    let daemon = Object::new(bus, DAEMON, DAEMON_PATH, DAEMON);
    let (reply,): (u32,) = daemon.call("RequestName", &(name, REPLACE_WITHOUT_QUEUE))?;
    anyhow::ensure!(NAME_OWNED.contains(&reply), "{name} is already in use");
    Ok(())
}

pub fn release_name(bus: &DBusConnection, name: &str) -> Result<()> {
    let daemon = Object::new(bus, DAEMON, DAEMON_PATH, DAEMON);
    daemon.call::<(u32,)>("ReleaseName", &(name,))?;
    Ok(())
}

pub fn is_owned(bus: &DBusConnection, name: &str) -> Result<bool> {
    let daemon = Object::new(bus, DAEMON, DAEMON_PATH, DAEMON);
    let (owned,): (bool,) = daemon.call("NameHasOwner", &(name,))?;
    Ok(owned)
}

pub fn reload(bus: &DBusConnection) -> Result<()> {
    let daemon = Object::new(bus, DAEMON, DAEMON_PATH, DAEMON);
    daemon.call::<()>("ReloadConfig", &())
}

pub struct Object<'a> {
    bus: &'a DBusConnection,
    service: &'a str,
    path: &'a str,
    interface: &'a str,
}

impl<'a> Object<'a> {
    pub fn new(
        bus: &'a DBusConnection,
        service: &'a str,
        path: &'a str,
        interface: &'a str,
    ) -> Self {
        Self {
            bus,
            service,
            path,
            interface,
        }
    }

    pub fn call<T: FromVariant>(&self, method: &str, arguments: &impl ToVariant) -> Result<T> {
        let reply = self.send(self.interface, method, arguments, DEFAULT_TIMEOUT_MS)?;
        read(method, &reply)
    }

    pub fn call_unhurried<T: FromVariant>(
        &self,
        method: &str,
        arguments: &impl ToVariant,
    ) -> Result<T> {
        let reply = self.send(self.interface, method, arguments, NO_TIMEOUT_MS)?;
        read(method, &reply)
    }

    pub fn property<T: FromVariant>(&self, name: &str) -> Result<T> {
        let arguments = (self.interface, name);
        let reply = self.send(PROPERTIES, "Get", &arguments, DEFAULT_TIMEOUT_MS)?;
        let (value,): (Variant,) = read(name, &reply)?;
        read(name, &value)
    }

    pub fn call_for_file(&self, method: &str, arguments: &impl ToVariant) -> Result<OwnedFd> {
        let (reply, files) = self.bus.call_with_unix_fd_list_sync(
            Some(self.service),
            self.path,
            self.interface,
            method,
            Some(&arguments.to_variant()),
            None,
            DBusCallFlags::NONE,
            DEFAULT_TIMEOUT_MS,
            None::<&UnixFDList>,
            Cancellable::NONE,
        )?;
        let (Handle(index),): (Handle,) = read(method, &reply)?;
        Ok(files.context("no file was sent")?.get(index)?)
    }

    fn send(
        &self,
        interface: &str,
        method: &str,
        arguments: &impl ToVariant,
        timeout_ms: i32,
    ) -> Result<Variant, glib::Error> {
        self.bus.call_sync(
            Some(self.service),
            self.path,
            interface,
            method,
            Some(&arguments.to_variant()),
            None,
            DBusCallFlags::NONE,
            timeout_ms,
            Cancellable::NONE,
        )
    }
}

fn read<T: FromVariant>(what: &str, value: &Variant) -> Result<T> {
    T::from_variant(value).with_context(|| format!("unexpected reply to {what}: {}", value.type_()))
}
