use std::fmt::Write;
use std::path::PathBuf;
use std::{env, fs};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=src/protocol.wl");
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let source = fs::read_to_string("src/protocol.wl")?;
    let code = generate_protocol_code(&source)?;
    fs::write(out_dir.join("protocol_generated.rs"), code)?;
    Ok(())
}

#[derive(Clone, Debug)]
enum ArgType {
    U32,
    I32,
    Fixed,
    Text { nullable: bool },
    Object { nullable: bool },
    NewId { interface: Option<String> },
    Array,
    Fd,
}

#[derive(Clone, Debug)]
struct Message {
    name: String,
    opcode: u16,
    args: Vec<(String, ArgType)>,
    is_destructor: bool,
    is_oneshot: bool,
}

#[derive(Clone, Debug)]
struct Interface {
    name: String,
    version: u32,
    is_global: bool,
    requests: Vec<Message>,
    events: Vec<Message>,
}

const BROADCAST_GROUPS: &[(&str, &str)] = &[
    ("pointers", "wl_pointer"),
    ("keyboards", "wl_keyboard"),
    ("outputs", "wl_output"),
    ("data_devices", "wl_data_device"),
    ("relative_pointers", "zwp_relative_pointer_v1"),
    ("data_control_devices", "zwlr_data_control_device_v1"),
    ("ext_data_control_devices", "ext_data_control_device_v1"),
    (
        "primary_selection_devices",
        "zwp_primary_selection_device_v1",
    ),
    (
        "foreign_toplevel_managers",
        "zwlr_foreign_toplevel_manager_v1",
    ),
    ("foreign_toplevel_lists", "ext_foreign_toplevel_list_v1"),
    ("workspace_managers", "ext_workspace_manager_v1"),
    ("locked_pointers", "zwp_locked_pointer_v1"),
    ("confined_pointers", "zwp_confined_pointer_v1"),
    ("shortcut_inhibitors", "zwp_keyboard_shortcuts_inhibitor_v1"),
    ("global_shortcuts", "hyprland_global_shortcut_v1"),
];

fn is_oneshot(iface: &str, event: &str) -> bool {
    matches!(
        (iface, event),
        ("wl_callback", "done")
            | ("wp_presentation_feedback", "presented" | "discarded")
            | ("zwlr_screencopy_frame_v1", "ready" | "failed")
    )
}

fn parse_arg_type(raw: &str, line: usize) -> ArgType {
    let t = raw.trim();
    if let Some(inner) = t.strip_prefix("new_id<").and_then(|s| s.strip_suffix('>')) {
        return ArgType::NewId {
            interface: Some(inner.trim().to_string()),
        };
    }
    if t == "new_id" {
        return ArgType::NewId { interface: None };
    }
    if t.starts_with("object<") {
        return ArgType::Object {
            nullable: t.ends_with(">?"),
        };
    }
    match t {
        "object?" => ArgType::Object { nullable: true },
        "object" => ArgType::Object { nullable: false },
        "string?" => ArgType::Text { nullable: true },
        "string" => ArgType::Text { nullable: false },
        "u32" => ArgType::U32,
        "i32" => ArgType::I32,
        "fixed" => ArgType::Fixed,
        "array" => ArgType::Array,
        "fd" => ArgType::Fd,
        other => panic!("src/protocol.wl:{line}: unknown arg type '{other}'"),
    }
}

fn parse_protocol(source: &str) -> Vec<Interface> {
    let mut interfaces = Vec::new();
    let mut current: Option<Interface> = None;

    for (idx, raw) in source.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        if let Some((is_global, decl)) = line
            .strip_prefix("global interface ")
            .map(|r| (true, r))
            .or_else(|| line.strip_prefix("interface ").map(|r| (false, r)))
        {
            let mut parts = decl.trim_end_matches('{').split_whitespace();
            let name = parts.next().expect("missing interface name").to_string();
            let version: u32 = parts
                .next()
                .expect("missing version")
                .parse()
                .expect("bad version");
            current = Some(Interface {
                name,
                version,
                is_global,
                requests: Vec::new(),
                events: Vec::new(),
            });
            continue;
        }
        if line == "}" {
            if let Some(iface) = current.take() {
                interfaces.push(iface);
            }
            continue;
        }
        let Some((is_req, body)) = line
            .strip_prefix("request ")
            .map(|r| (true, r))
            .or_else(|| line.strip_prefix("event ").map(|r| (false, r)))
        else {
            continue;
        };
        let is_destructor = body.contains("[destructor]");
        let explicit_oneshot = body.contains("[oneshot]");
        let clean = body.replace("[destructor]", "").replace("[oneshot]", "");
        let (msg_name, rest) = clean.trim().split_once('(').expect("missing '('");
        let (args_str, _) = rest.rsplit_once(')').expect("missing ')'");
        let mut args = Vec::new();
        for piece in args_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (aname, aty) = piece.split_once(':').expect("missing ':'");
            args.push((aname.trim().to_string(), parse_arg_type(aty, line_no)));
        }
        let iface = current.as_mut().expect("message outside interface");
        let name = msg_name.trim().to_string();
        let is_oneshot = explicit_oneshot || (!is_req && is_oneshot(&iface.name, &name));
        let list = if is_req {
            &mut iface.requests
        } else {
            &mut iface.events
        };
        let opcode = list.len() as u16;
        list.push(Message {
            name,
            opcode,
            args,
            is_destructor,
            is_oneshot,
        });
    }
    interfaces
}

fn pascal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut cap = true;
    for ch in s.chars() {
        if ch == '_' {
            cap = true;
        } else if cap {
            out.push(ch.to_ascii_uppercase());
            cap = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn req_type(t: &ArgType) -> &'static str {
    match t {
        ArgType::U32 | ArgType::Object { nullable: false } | ArgType::NewId { .. } => "u32",
        ArgType::I32 | ArgType::Fixed => "i32",
        ArgType::Text { nullable: false } => "&str",
        ArgType::Text { nullable: true } => "Option<&str>",
        ArgType::Object { nullable: true } => "Option<u32>",
        ArgType::Array => "&[u8]",
        ArgType::Fd => "std::os::fd::OwnedFd",
    }
}

fn evt_type(t: &ArgType) -> &'static str {
    match t {
        ArgType::Fd => "std::os::fd::BorrowedFd<'_>",
        other => req_type(other),
    }
}

fn generate_protocol_code(source: &str) -> Result<String, Box<dyn std::error::Error>> {
    let interfaces = parse_protocol(source);
    let groups: Vec<(&str, &str)> = BROADCAST_GROUPS
        .iter()
        .copied()
        .filter(|&(_, n)| interfaces.iter().any(|i| i.name == n))
        .collect();

    let mut code = String::with_capacity(128 * 1024);

    writeln!(code, "#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]")?;
    writeln!(code, "pub enum ObjectKind {{")?;
    for iface in &interfaces {
        writeln!(code, "    {},", pascal(&iface.name))?;
    }
    writeln!(code, "}}\n")?;

    writeln!(code, "pub const PROTOCOL_GLOBALS: &[(&str, u32)] = &[")?;
    for iface in &interfaces {
        if iface.is_global {
            writeln!(code, "    (\"{}\", {}),", iface.name, iface.version)?;
        }
    }
    writeln!(code, "];\n")?;

    writeln!(code, "#[derive(Clone, Copy, Debug, Eq, PartialEq)]")?;
    writeln!(
        code,
        "pub struct BoundObject {{ pub id: u32, pub version: u32 }}\n"
    )?;

    writeln!(code, "pub struct ObjectTable {{")?;
    writeln!(
        code,
        "    pub objects: std::collections::HashMap<u32, (ObjectKind, u32)>,"
    )?;
    for (field, _) in &groups {
        writeln!(code, "    pub {field}: Vec<BoundObject>,")?;
    }
    writeln!(code, "    pub next_server_id: u32,")?;
    writeln!(code, "}}\n")?;

    writeln!(
        code,
        "impl Default for ObjectTable {{ fn default() -> Self {{ Self::new() }} }}\n"
    )?;
    writeln!(code, "impl ObjectTable {{")?;
    writeln!(code, "    pub const SERVER_ID_MIN: u32 = 0xFF00_0000;")?;
    writeln!(code, "    pub fn new() -> Self {{")?;
    writeln!(
        code,
        "        let mut objects = std::collections::HashMap::new();"
    )?;
    writeln!(
        code,
        "        objects.insert(1, (ObjectKind::WlDisplay, 1));"
    )?;
    writeln!(code, "        Self {{ objects,")?;
    for (field, _) in &groups {
        writeln!(code, "            {field}: Vec::new(),")?;
    }
    writeln!(code, "            next_server_id: Self::SERVER_ID_MIN, }}")?;
    writeln!(code, "    }}")?;
    writeln!(
        code,
        "    pub fn insert_object(&mut self, id: u32, kind: ObjectKind, version: u32) {{"
    )?;
    writeln!(code, "        self.objects.insert(id, (kind, version));")?;
    writeln!(code, "        match kind {{")?;
    for (field, name) in &groups {
        writeln!(
            code,
            "            ObjectKind::{} => {{ if !self.{field}.iter().any(|e| e.id == id) {{ self.{field}.push(BoundObject {{ id, version }}); }} }}",
            pascal(name)
        )?;
    }
    writeln!(code, "            _ => {{}}")?;
    writeln!(code, "        }}\n    }}")?;
    writeln!(code, "    pub fn remove_object(&mut self, id: u32) {{")?;
    writeln!(
        code,
        "        if let Some((kind, _)) = self.objects.remove(&id) {{"
    )?;
    writeln!(code, "            match kind {{")?;
    for (field, name) in &groups {
        writeln!(
            code,
            "                ObjectKind::{} => self.{field}.retain(|e| e.id != id),",
            pascal(name)
        )?;
    }
    writeln!(code, "                _ => {{}}")?;
    writeln!(code, "            }}\n        }}\n    }}")?;
    writeln!(code, "    pub fn allocate_server_id(&mut self) -> u32 {{")?;
    writeln!(code, "        loop {{")?;
    writeln!(code, "            let c = self.next_server_id;")?;
    writeln!(
        code,
        "            self.next_server_id = if c == u32::MAX {{ Self::SERVER_ID_MIN }} else {{ c + 1 }};"
    )?;
    writeln!(
        code,
        "            if !self.objects.contains_key(&c) {{ return c; }}"
    )?;
    writeln!(code, "        }}\n    }}\n}}\n")?;

    writeln!(
        code,
        "pub fn object_kind_from_interface(name: &str) -> Option<ObjectKind> {{"
    )?;
    writeln!(code, "    match name {{")?;
    for iface in &interfaces {
        if iface.is_global {
            writeln!(
                code,
                "        \"{}\" => Some(ObjectKind::{}),",
                iface.name,
                pascal(&iface.name)
            )?;
        }
    }
    writeln!(code, "        _ => None, }}\n}}\n")?;

    writeln!(code, "impl crate::wire::ClientConnection {{")?;
    for iface in &interfaces {
        for ev in &iface.events {
            write!(
                code,
                "    pub fn send_{}_{}(&mut self, target_id: u32",
                iface.name, ev.name
            )?;
            for (aname, aty) in &ev.args {
                write!(code, ", {aname}: {}", evt_type(aty))?;
            }
            writeln!(code, ") {{")?;
            writeln!(
                code,
                "        let mut b = crate::wire::WireBuilder::new(target_id, {});",
                ev.opcode
            )?;
            let mut fd_arg = None;
            for (aname, aty) in &ev.args {
                match aty {
                    ArgType::U32 | ArgType::NewId { .. } | ArgType::Object { nullable: false } => {
                        writeln!(code, "        b.put_u32({aname});")?;
                    }
                    ArgType::Object { nullable: true } => {
                        writeln!(code, "        b.put_u32({aname}.unwrap_or(0));")?;
                    }
                    ArgType::I32 | ArgType::Fixed => {
                        writeln!(code, "        b.put_i32({aname});")?;
                    }
                    ArgType::Text { nullable: false } => {
                        writeln!(code, "        b.put_string({aname});")?;
                    }
                    ArgType::Text { nullable: true } => {
                        writeln!(
                            code,
                            "        match {aname} {{ Some(t) => b.put_string(t), None => b.put_u32(0) }};"
                        )?;
                    }
                    ArgType::Array => {
                        writeln!(code, "        b.put_array({aname});")?;
                    }
                    ArgType::Fd => fd_arg = Some(aname.as_str()),
                }
            }
            if let Some(fd) = fd_arg {
                writeln!(code, "        self.queue_packet_with_fd(b.finish(), {fd});")?;
            } else {
                writeln!(code, "        self.queue_packet(b.finish());")?;
            }
            if ev.is_oneshot {
                writeln!(
                    code,
                    "        if target_id < ObjectTable::SERVER_ID_MIN {{ self.send_wl_display_delete_id(1, target_id); }}"
                )?;
            }
            writeln!(code, "    }}")?;
        }
    }
    writeln!(code, "}}\n")?;

    writeln!(code, "pub trait GeneratedDispatcher {{")?;
    for iface in &interfaces {
        for req in &iface.requests {
            write!(
                code,
                "    #[allow(unused_variables)] fn on_{}_{}(&mut self, conn: &mut crate::wire::ClientConnection, table: &mut ObjectTable, cid: u32, oid: u32, ver: u32",
                iface.name, req.name
            )?;
            for (aname, aty) in &req.args {
                write!(code, ", a_{aname}: {}", req_type(aty))?;
            }
            writeln!(code, ") {{}}")?;
        }
    }
    writeln!(code, "}}\n")?;

    writeln!(
        code,
        "pub fn dispatch_packet<D: GeneratedDispatcher>(d: &mut D, cid: u32, oid: u32, opcode: u16, r: &mut crate::wire::WireReader<'_>, table: &mut ObjectTable, conn: &mut crate::wire::ClientConnection) -> Result<(), crate::wire::WireError> {{"
    )?;
    writeln!(
        code,
        "    let Some(&(kind, ver)) = table.objects.get(&oid) else {{ return Err(crate::wire::WireError::UnknownObject(oid)); }};"
    )?;
    writeln!(code, "    match kind {{")?;
    for iface in &interfaces {
        writeln!(
            code,
            "        ObjectKind::{} => match opcode {{",
            pascal(&iface.name)
        )?;
        for req in &iface.requests {
            writeln!(code, "            {} => {{", req.opcode)?;
            for (aname, aty) in &req.args {
                match aty {
                    ArgType::U32 | ArgType::Object { nullable: false } => {
                        writeln!(code, "                let a_{aname} = r.read_u32()?;")?;
                    }
                    ArgType::I32 | ArgType::Fixed => {
                        writeln!(code, "                let a_{aname} = r.read_i32()?;")?;
                    }
                    ArgType::Text { nullable: false } => {
                        writeln!(code, "                let a_{aname} = r.read_string()?;")?;
                    }
                    ArgType::Text { nullable: true } => {
                        writeln!(
                            code,
                            "                let a_{aname} = r.read_optional_string()?;"
                        )?;
                    }
                    ArgType::Object { nullable: true } => {
                        writeln!(
                            code,
                            "                let a_{aname} = match r.read_u32()? {{ 0 => None, id => Some(id) }};"
                        )?;
                    }
                    ArgType::Array => {
                        writeln!(code, "                let a_{aname} = r.read_array()?;")?;
                    }
                    ArgType::Fd => {
                        writeln!(code, "                let a_{aname} = r.take_fd()?;")?;
                    }
                    ArgType::NewId { interface: Some(t) } => {
                        writeln!(code, "                let a_{aname} = r.read_u32()?;")?;
                        writeln!(
                            code,
                            "                table.insert_object(a_{aname}, ObjectKind::{}, ver);",
                            pascal(t)
                        )?;
                    }
                    ArgType::NewId { interface: None } => {
                        writeln!(code, "                let a_{aname} = r.read_u32()?;")?;
                    }
                }
            }
            write!(
                code,
                "                d.on_{}_{}(conn, table, cid, oid, ver",
                iface.name, req.name
            )?;
            for (aname, aty) in &req.args {
                match aty {
                    ArgType::Text { nullable: false } => write!(code, ", &a_{aname}")?,
                    ArgType::Text { nullable: true } => write!(code, ", a_{aname}.as_deref()")?,
                    _ => write!(code, ", a_{aname}")?,
                }
            }
            writeln!(code, ");")?;
            if req.is_destructor {
                writeln!(code, "                table.remove_object(oid);")?;
                writeln!(
                    code,
                    "                if oid < ObjectTable::SERVER_ID_MIN {{ conn.send_wl_display_delete_id(1, oid); }}"
                )?;
            }
            writeln!(code, "            }}")?;
        }
        writeln!(
            code,
            "            other => return Err(crate::wire::WireError::UnknownOpcode(other)),"
        )?;
        writeln!(code, "        }},")?;
    }
    writeln!(code, "    }}\n    Ok(())\n}}")?;
    Ok(code)
}
