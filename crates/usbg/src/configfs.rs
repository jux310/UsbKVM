//! ConfigFS USB gadget: device attributes,
//! strings, configurations, FunctionFS and HID functions, function links, UDC
//! binding and removal.
//!
//! Attribute formats are in [`attr`] (pure). The filesystem operations only
//! need std and work on any Unix, but are meaningful only on Linux ConfigFS,
//! where `mkdir` of a gadget, config or function creates its attribute files
//! and subdirectories.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const GADGETS_PATH: &str = "/sys/kernel/config/usb_gadget";

/// ConfigFS attribute value formats.
pub mod attr {
    /// u16 as hex: `0x%04x\n`.
    pub fn hex16(v: u16) -> String {
        format!("0x{v:04x}\n")
    }

    /// u8 as hex: `0x%02x\n`.
    pub fn hex8(v: u8) -> String {
        format!("0x{v:02x}\n")
    }

    /// Decimal with a newline.
    pub fn int(v: impl std::fmt::Display) -> String {
        format!("{v}\n")
    }

    /// One line: trailing newlines trimmed, one appended.
    pub fn line(v: &str) -> String {
        format!("{}\n", v.trim_end_matches('\n'))
    }

    /// Hex read: optional `0x`, trailing newline; empty reads as 0.
    pub fn parse_hex(s: &str) -> Option<u32> {
        let s = s.trim_end_matches('\n');
        if s.is_empty() {
            return Some(0);
        }
        u32::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok()
    }

    /// Decimal read: trailing newline; empty reads as 0.
    pub fn parse_int(s: &str) -> Option<u32> {
        let s = s.trim_end_matches('\n');
        if s.is_empty() {
            return Some(0);
        }
        s.parse().ok()
    }

    /// `ReadDevMajorMinor`: `major:minor\n`; `None` when empty or malformed.
    pub fn parse_dev(s: &str) -> Option<(u32, u32)> {
        let (a, b) = s.trim_end_matches('\n').split_once(':')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    }

    /// Strings directory name for a language: `0x409`.
    pub fn lang_dir(lang: u16) -> String {
        format!("0x{lang:x}")
    }
}

fn write_attr(path: &Path, value: impl AsRef<[u8]>) -> io::Result<()> {
    fs::write(path, value).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn read_attr(path: &Path) -> io::Result<String> {
    fs::read_to_string(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn bad_value(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{}: unexpected value", path.display()))
}

fn read_hex(path: &Path) -> io::Result<u32> {
    attr::parse_hex(&read_attr(path)?).ok_or_else(|| bad_value(path))
}

fn read_int(path: &Path) -> io::Result<u32> {
    attr::parse_int(&read_attr(path)?).ok_or_else(|| bad_value(path))
}

fn mkdir(path: &Path) -> io::Result<()> {
    fs::create_dir(path).map_err(|e| io::Error::new(e.kind(), format!("mkdir {}: {e}", path.display())))
}

fn rmdir(path: &Path) -> io::Result<()> {
    fs::remove_dir(path).map_err(|e| io::Error::new(e.kind(), format!("rmdir {}: {e}", path.display())))
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() { Ok(()) } else { mkdir(path) }
}

fn entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut v = Vec::new();
    match fs::read_dir(dir) {
        Ok(rd) => {
            for e in rd {
                v.push(e?.path());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    v.sort();
    Ok(v)
}

/// Device descriptor fields of the gadget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceIds {
    pub id_vendor: u16,
    pub id_product: u16,
    pub bcd_device: u16,
    pub bcd_usb: u16,
    pub device_class: u8,
    pub device_subclass: u8,
    pub device_protocol: u8,
}

impl DeviceIds {
    /// The DisplayLink identity the daemon presents to the host.
    pub const USBKVM: Self =
        Self { id_vendor: 0x17e9, id_product: 0x4010, bcd_device: 0x0130, bcd_usb: 0x0200, device_class: 0, device_subclass: 0, device_protocol: 0 };
}

/// A gadget directory under `/sys/kernel/config/usb_gadget`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gadget {
    path: PathBuf,
}

impl Gadget {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `/sys/kernel/config/usb_gadget/<name>`.
    pub fn named(name: &str) -> Self {
        Self::new(Path::new(GADGETS_PATH).join(name))
    }

    /// Gadget directories present under `base`.
    pub fn list(base: &Path) -> io::Result<Vec<Gadget>> {
        Ok(entries(base)?.into_iter().filter(|p| p.is_dir()).map(Gadget::new).collect())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    /// `mkdir` of the gadget (no-op if it exists); the parent must exist.
    pub fn ensure_created(&self) -> io::Result<()> {
        ensure_dir(&self.path)
    }

    pub fn set_ids(&self, ids: &DeviceIds) -> io::Result<()> {
        let p = &self.path;
        write_attr(&p.join("idVendor"), attr::hex16(ids.id_vendor))?;
        write_attr(&p.join("idProduct"), attr::hex16(ids.id_product))?;
        write_attr(&p.join("bcdDevice"), attr::hex16(ids.bcd_device))?;
        write_attr(&p.join("bcdUSB"), attr::hex16(ids.bcd_usb))?;
        write_attr(&p.join("bDeviceClass"), attr::hex8(ids.device_class))?;
        write_attr(&p.join("bDeviceSubClass"), attr::hex8(ids.device_subclass))?;
        write_attr(&p.join("bDeviceProtocol"), attr::hex8(ids.device_protocol))
    }

    pub fn ids(&self) -> io::Result<DeviceIds> {
        let p = &self.path;
        Ok(DeviceIds {
            id_vendor: read_hex(&p.join("idVendor"))? as u16,
            id_product: read_hex(&p.join("idProduct"))? as u16,
            bcd_device: read_hex(&p.join("bcdDevice"))? as u16,
            bcd_usb: read_hex(&p.join("bcdUSB"))? as u16,
            device_class: read_hex(&p.join("bDeviceClass"))? as u8,
            device_subclass: read_hex(&p.join("bDeviceSubClass"))? as u8,
            device_protocol: read_hex(&p.join("bDeviceProtocol"))? as u8,
        })
    }

    /// Creates `strings/<lang>` if needed and writes the three device strings.
    pub fn set_strings(&self, lang: u16, manufacturer: &str, product: &str, serial: &str) -> io::Result<()> {
        let dir = self.path.join("strings").join(attr::lang_dir(lang));
        ensure_dir(&dir)?;
        write_attr(&dir.join("manufacturer"), attr::line(manufacturer))?;
        write_attr(&dir.join("product"), attr::line(product))?;
        write_attr(&dir.join("serialnumber"), attr::line(serial))
    }

    /// A configuration such as `c.1` (not created until [`Config::ensure_created`]).
    pub fn config(&self, name: &str) -> Config {
        Config { path: self.path.join("configs").join(name) }
    }

    pub fn configs(&self) -> io::Result<Vec<Config>> {
        Ok(entries(&self.path.join("configs"))?.into_iter().map(|path| Config { path }).collect())
    }

    /// `functions/ffs.<name>`. The instance name is also the FunctionFS mount
    /// source and must be unique across all gadgets.
    pub fn ffs(&self, name: &str) -> Function {
        Function::new(self.path.join("functions").join(format!("ffs.{name}")))
    }

    /// `functions/hid.<name>`.
    pub fn hid(&self, name: &str) -> HidFunction {
        HidFunction(Function::new(self.path.join("functions").join(format!("hid.{name}"))))
    }

    pub fn functions(&self) -> io::Result<Vec<Function>> {
        Ok(entries(&self.path.join("functions"))?.into_iter().map(Function::new).collect())
    }

    /// The bound UDC name, empty when unbound.
    pub fn udc(&self) -> io::Result<String> {
        Ok(read_attr(&self.path.join("UDC"))?.trim_end_matches('\n').to_owned())
    }

    /// Writes the UDC name: attaches the gadget to the host.
    pub fn bind(&self, udc: &str) -> io::Result<()> {
        write_attr(&self.path.join("UDC"), attr::line(udc))
    }

    /// Writes an empty UDC: detaches the gadget.
    pub fn unbind(&self) -> io::Result<()> {
        write_attr(&self.path.join("UDC"), "\n")
    }

    /// Removes the whole gadget: function links and strings of every config,
    /// the configs, the functions, the device strings and the gadget
    /// directory. Refuses (`ResourceBusy`) while bound to a UDC. FunctionFS
    /// instances must be unmounted (and their files closed) first.
    pub fn remove(&self) -> io::Result<()> {
        if !self.exists() {
            return Ok(());
        }
        if !self.udc()?.is_empty() {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("{} is bound to a UDC; unbind it first", self.path.display())));
        }
        for config in self.configs()? {
            config.remove()?;
        }
        for function in self.functions()? {
            function.remove()?;
        }
        for lang in entries(&self.path.join("strings"))? {
            rmdir(&lang)?;
        }
        rmdir(&self.path)
    }
}

/// A configuration directory (`configs/c.1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    path: PathBuf,
}

impl Config {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    pub fn ensure_created(&self) -> io::Result<()> {
        ensure_dir(&self.path)
    }

    /// `MaxPower` in mA (at most 2040).
    pub fn set_max_power(&self, ma: u16) -> io::Result<()> {
        if ma > 2040 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "MaxPower above 2040 mA"));
        }
        write_attr(&self.path.join("MaxPower"), attr::int(ma))
    }

    pub fn max_power(&self) -> io::Result<u16> {
        Ok(read_int(&self.path.join("MaxPower"))? as u16)
    }

    /// `bmAttributes` (0x80 bus powered, 0x40 self powered, 0x20 remote wakeup).
    pub fn set_attributes(&self, attributes: u8) -> io::Result<()> {
        write_attr(&self.path.join("bmAttributes"), attr::int(attributes))
    }

    /// Reads `bmAttributes`; the kernel prints it as hex (`0x80`).
    pub fn attributes(&self) -> io::Result<u8> {
        Ok(read_hex(&self.path.join("bmAttributes"))? as u8)
    }

    /// Creates `strings/<lang>` and writes the configuration string.
    pub fn set_string(&self, lang: u16, configuration: &str) -> io::Result<()> {
        let dir = self.path.join("strings").join(attr::lang_dir(lang));
        ensure_dir(&dir)?;
        write_attr(&dir.join("configuration"), attr::line(configuration))
    }

    fn link_path(&self, function: &Function) -> PathBuf {
        self.path.join(function.dir_name())
    }

    /// Symlinks the function into this config (no-op if already linked).
    pub fn link(&self, function: &Function) -> io::Result<()> {
        let link = self.link_path(function);
        if fs::symlink_metadata(&link).is_ok() {
            return Ok(());
        }
        std::os::unix::fs::symlink(function.path(), &link).map_err(|e| io::Error::new(e.kind(), format!("link {}: {e}", link.display())))
    }

    /// Removes the function's link (no-op if not linked).
    pub fn unlink(&self, function: &Function) -> io::Result<()> {
        let link = self.link_path(function);
        if fs::symlink_metadata(&link).is_err() {
            return Ok(());
        }
        fs::remove_file(&link).map_err(|e| io::Error::new(e.kind(), format!("unlink {}: {e}", link.display())))
    }

    /// Names (`type.instance`) of the linked functions.
    pub fn linked(&self) -> io::Result<Vec<String>> {
        Ok(entries(&self.path)?
            .into_iter()
            .filter(|p| fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(false))
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .collect())
    }

    /// `RemoveAllFunctions`: removes every function link.
    pub fn unlink_all(&self) -> io::Result<()> {
        for name in self.linked()? {
            fs::remove_file(self.path.join(name))?;
        }
        Ok(())
    }

    /// Unlinks all functions, removes the config strings and the config.
    pub fn remove(&self) -> io::Result<()> {
        if !self.exists() {
            return Ok(());
        }
        self.unlink_all()?;
        for lang in entries(&self.path.join("strings"))? {
            rmdir(&lang)?;
        }
        rmdir(&self.path)
    }
}

/// A function directory (`functions/<type>.<instance>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    path: PathBuf,
}

impl Function {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `type.instance`.
    pub fn dir_name(&self) -> &str {
        self.path.file_name().and_then(|n| n.to_str()).unwrap_or("")
    }

    /// `ffs`, `hid`, ...
    pub fn kind(&self) -> &str {
        self.dir_name().split_once('.').map_or("", |(t, _)| t)
    }

    /// The instance name after the first dot.
    pub fn instance(&self) -> &str {
        self.dir_name().split_once('.').map_or("", |(_, n)| n)
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    pub fn ensure_created(&self) -> io::Result<()> {
        ensure_dir(&self.path)
    }

    /// `rmdir` of the function; unlink it from every config first.
    pub fn remove(&self) -> io::Result<()> {
        if self.exists() { rmdir(&self.path) } else { Ok(()) }
    }

    /// FunctionFS only: `ready` is 1 once descriptors and strings were written.
    pub fn ffs_ready(&self) -> io::Result<bool> {
        Ok(read_int(&self.path.join("ready"))? != 0)
    }
}

/// HID function attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HidConfig<'a> {
    pub subclass: u8,
    pub protocol: u8,
    pub no_out_endpoint: bool,
    pub report_length: u16,
    pub report_desc: &'a [u8],
}

impl HidConfig<'static> {
    /// `hid.bkb`: boot keyboard with the LED output endpoint.
    pub fn boot_keyboard() -> Self {
        Self {
            subclass: 1,
            protocol: 1,
            no_out_endpoint: false,
            // Modifiers, reserved, 6 key codes.
            report_length: 8,
            report_desc: crate::hid::descriptors::BOOT_KEYBOARD,
        }
    }

    /// `hid.bms`: boot mouse.
    pub fn boot_mouse() -> Self {
        Self {
            subclass: 1,
            protocol: 2,
            no_out_endpoint: true,
            // Buttons, X, Y, wheel.
            report_length: 4,
            report_desc: crate::hid::descriptors::BOOT_MOUSE,
        }
    }
}

impl<'a> HidConfig<'a> {
    /// `hid.cms`: the composite absolute mouse + wheel of [`crate::hid::composite_mouse_descriptor`].
    pub fn composite_mouse(desc: &'a crate::hid::HidDescriptor) -> Self {
        Self { subclass: 0, protocol: 0, no_out_endpoint: true, report_length: desc.max_report_len as u16, report_desc: &desc.bytes }
    }
}

/// A `hid.<name>` function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HidFunction(pub Function);

impl std::ops::Deref for HidFunction {
    type Target = Function;
    fn deref(&self) -> &Function {
        &self.0
    }
}

impl HidFunction {
    /// Writes the attributes in this order (subclass, protocol,
    /// no_out_endpoint, report_length, report_desc). Only valid while the
    /// function is not linked into a bound config.
    pub fn configure(&self, c: &HidConfig<'_>) -> io::Result<()> {
        let p = self.path();
        write_attr(&p.join("subclass"), attr::int(c.subclass))?;
        write_attr(&p.join("protocol"), attr::int(c.protocol))?;
        write_attr(&p.join("no_out_endpoint"), attr::int(c.no_out_endpoint as u8))?;
        write_attr(&p.join("report_length"), attr::int(c.report_length))?;
        write_attr(&p.join("report_desc"), c.report_desc)
    }

    pub fn read_config(&self) -> io::Result<(u8, u8, bool, u16, Vec<u8>)> {
        let p = self.path();
        Ok((
            read_int(&p.join("subclass"))? as u8,
            read_int(&p.join("protocol"))? as u8,
            read_int(&p.join("no_out_endpoint"))? != 0,
            read_int(&p.join("report_length"))? as u16,
            fs::read(p.join("report_desc"))?,
        ))
    }

    /// `dev` (major, minor) of the `/dev/hidgN` node. The node itself exists
    /// only while the gadget is bound; see `devutils::find_dev_path`.
    pub fn dev(&self) -> io::Result<Option<(u32, u32)>> {
        Ok(attr::parse_dev(&read_attr(&self.path().join("dev"))?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribute_formats() {
        assert_eq!(attr::hex16(0x17e9), "0x17e9\n");
        assert_eq!(attr::hex16(0x200), "0x0200\n");
        assert_eq!(attr::hex8(0), "0x00\n");
        assert_eq!(attr::int(500u16), "500\n");
        assert_eq!(attr::line("UsbKVM\n\n"), "UsbKVM\n");
        assert_eq!(attr::line(""), "\n");
        assert_eq!(attr::lang_dir(0x409), "0x409");
        assert_eq!(attr::parse_hex("0x17e9\n"), Some(0x17e9));
        assert_eq!(attr::parse_hex("ff"), Some(0xff));
        assert_eq!(attr::parse_hex("\n"), Some(0));
        assert_eq!(attr::parse_hex("zz"), None);
        assert_eq!(attr::parse_int("1\n"), Some(1));
        assert_eq!(attr::parse_dev("236:3\n"), Some((236, 3)));
        assert_eq!(attr::parse_dev("\n"), None);
    }

    #[test]
    fn function_names() {
        let g = Gadget::named("zk");
        let f = g.ffs("dl");
        assert_eq!(f.path(), Path::new("/sys/kernel/config/usb_gadget/zk/functions/ffs.dl"));
        assert_eq!((f.kind(), f.instance(), f.dir_name()), ("ffs", "dl", "ffs.dl"));
        let h = g.hid("bkb");
        assert_eq!((h.kind(), h.instance()), ("hid", "bkb"));
        assert_eq!(g.config("c.1").path(), Path::new("/sys/kernel/config/usb_gadget/zk/configs/c.1"));
    }

    #[test]
    fn hid_configs_have_reference_attributes() {
        let k = HidConfig::boot_keyboard();
        assert_eq!((k.subclass, k.protocol, k.no_out_endpoint, k.report_length), (1, 1, false, 8));
        let m = HidConfig::boot_mouse();
        assert_eq!((m.subclass, m.protocol, m.no_out_endpoint, m.report_length), (1, 2, true, 4));
        let d = crate::hid::composite_mouse_descriptor();
        let c = HidConfig::composite_mouse(&d);
        assert_eq!((c.subclass, c.protocol, c.no_out_endpoint, c.report_length), (0, 0, true, 6));
    }

    /// Links, the bound-UDC refusal and config removal on a plain directory
    /// laid out like ConfigFS.
    #[test]
    fn links_and_bound_refusal() {
        let base = std::env::temp_dir().join(format!("usbg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let g = Gadget::new(base.join("g"));
        fs::create_dir_all(g.path().join("functions")).unwrap();
        fs::create_dir_all(g.path().join("configs")).unwrap();
        fs::write(g.path().join("UDC"), "\n").unwrap();
        let c = g.config("c.1");
        c.ensure_created().unwrap();
        let f = g.ffs("x");
        f.ensure_created().unwrap();
        assert!(c.linked().unwrap().is_empty());
        c.link(&f).unwrap();
        c.link(&f).unwrap();
        assert_eq!(c.linked().unwrap(), vec!["ffs.x".to_owned()]);
        fs::write(g.path().join("UDC"), "some.udc\n").unwrap();
        assert_eq!(g.remove().unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        assert!(c.exists() && f.exists());
        c.unlink(&f).unwrap();
        c.unlink(&f).unwrap();
        c.link(&f).unwrap();
        c.remove().unwrap();
        f.remove().unwrap();
        assert!(!c.exists() && !f.exists());
        fs::remove_dir_all(&base).unwrap();
    }
}
