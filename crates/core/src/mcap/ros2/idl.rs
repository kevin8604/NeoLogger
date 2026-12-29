//! Convert the ROS message subset of IDL to the same field declarations used
//! by the .msg compiler. Includes are references, never filesystem access.
use super::{ident, type_name, MAX_DEPTH, MAX_FIELDS, MAX_SOURCE};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

type Blocks = BTreeMap<String, String>;

/// Leave .msg definitions untouched. MCAP may concatenate several IDL files
/// (including the root) with separator lines and "IDL: pkg/msg/Type" headers.
pub fn normalize(name: &str, source: &str) -> Result<Option<String>, String> {
    if source.len() > MAX_SOURCE {
        return Err("单个消息定义超过 1 MiB".into());
    }
    let first = source
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        // Both .msg comments and IDL preprocessor lines start with '#'.
        .find(|s| !s.starts_with('#') && !s.bytes().all(|b| b == b'='));
    let Some(first) = first else { return Ok(None) };
    if !["@", "//", "/*", "IDL:"]
        .iter()
        .any(|s| first.starts_with(s))
        && !matches!(
            first
                .split("/*")
                .next()
                .and_then(|s| s.split_whitespace().next()),
            Some("module" | "struct" | "typedef" | "const" | "enum" | "union" | "interface")
        )
    {
        return Ok(None);
    }
    let name = type_name(name)?;
    let mut blocks = parse(source, name.split('/').next())?;
    let mut text = blocks
        .remove(&name)
        .ok_or_else(|| format!("IDL 未声明 {name}"))?;
    for (ty, body) in blocks {
        writeln!(text, "MSG: {ty}\n{body}").unwrap();
    }
    if text.len() > MAX_SOURCE {
        return Err("IDL 转换结果超过 1 MiB".into());
    }
    Ok(Some(text))
}

/// Discover every declared message, including dependencies in other packages.
/// A package from the import path is only needed for unscoped structs.
pub fn parse(source: &str, package: Option<&str>) -> Result<Blocks, String> {
    if source.len() > MAX_SOURCE {
        return Err("单个消息定义超过 1 MiB".into());
    }
    let tokens = lex(source.trim_start_matches('\u{feff}'))?;
    let mut parser = Parser {
        tokens: &tokens,
        package,
        ..Default::default()
    };
    if let Err(e) = parser.declarations(&mut Vec::new()) {
        let offset = parser.tokens.first().map_or(source.len(), |s| {
            s.as_ptr() as usize - source.as_ptr() as usize
        });
        let line = 1 + source[..offset].bytes().filter(|b| *b == b'\n').count();
        return Err(format!("IDL 第 {line} 行 · {e}"));
    }
    if parser.blocks.is_empty() {
        return Err("IDL 未声明消息结构体".into());
    }
    Ok(parser.blocks)
}

fn lex(mut s: &str) -> Result<Vec<&str>, String> {
    let mut tokens = Vec::new();
    while !s.is_empty() {
        s = s.trim_start();
        let Some(c) = s.chars().next() else { break };
        if s.starts_with("//") || c == '#' || s.starts_with("====") || s.starts_with("IDL:") {
            let (line, rest) = s.split_once('\n').unwrap_or((s, ""));
            if let Some(header) = line.strip_prefix("IDL:") {
                tokens.push(&line[..4]);
                tokens.push(header.trim());
            } else if c == '#' {
                let directive = line[1..].split_whitespace().next().unwrap_or("");
                if !matches!(
                    directive,
                    "include" | "pragma" | "ifndef" | "define" | "endif"
                ) {
                    return Err(format!("IDL 不支持预处理指令 #{directive}"));
                }
            } else if c == '=' && !line.trim().bytes().all(|b| b == b'=') {
                return Err("IDL 分隔行无效".into());
            }
            s = rest;
            continue;
        }
        if let Some(comment) = s.strip_prefix("/*") {
            s = comment.split_once("*/").ok_or("IDL 块注释未结束")?.1;
            continue;
        }
        let n = if c == '"' || c == '\'' {
            let mut chars = s.char_indices().skip(1);
            loop {
                match chars.next() {
                    Some((i, ch)) if ch == c => break i + 1,
                    Some((_, '\\')) => {
                        chars.next();
                    }
                    None => return Err("IDL 字符串未结束".into()),
                    _ => {}
                }
            }
        } else if s.starts_with("::") {
            2
        } else if c.is_ascii_alphanumeric() || c == '_' {
            s.bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count()
        } else {
            c.len_utf8()
        };
        tokens.push(&s[..n]);
        if tokens.len() > MAX_FIELDS * 32 {
            return Err("IDL 符号数量超限".into());
        }
        s = &s[n..];
    }
    Ok(tokens)
}

#[derive(Default)]
struct Parser<'a> {
    tokens: &'a [&'a str],
    package: Option<&'a str>,
    aliases: Blocks,
    constants: BTreeMap<String, u32>,
    blocks: Blocks,
    fields: usize,
    size: usize,
}

#[derive(Default)]
struct Annotations {
    extent: Option<&'static str>,
    id: Option<u32>,
}

fn number(s: &str) -> Option<u32> {
    let digits = s.trim_end_matches(['u', 'U', 'l', 'L']);
    if !matches!(
        s[digits.len()..].to_ascii_lowercase().as_str(),
        "" | "u" | "l" | "ul" | "lu" | "ll" | "ull" | "llu"
    ) {
        return None;
    }
    let s = digits;
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else if s.starts_with('0') {
        u32::from_str_radix(s, 8).ok()
    } else {
        s.parse().ok()
    }
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &'a str {
        self.tokens.first().copied().unwrap_or("")
    }
    fn take(&mut self, s: &str) -> bool {
        if self.peek() != s {
            return false;
        }
        self.tokens = &self.tokens[1..];
        true
    }
    fn expect(&mut self, s: &str) -> Result<(), String> {
        if self.take(s) {
            Ok(())
        } else {
            Err(format!("需要 {s}，收到 {:?}", self.peek()))
        }
    }
    fn next(&mut self) -> Result<&'a str, String> {
        let (&head, tail) = self.tokens.split_first().ok_or("定义意外结束")?;
        self.tokens = tail;
        Ok(head)
    }
    fn identifier(&mut self) -> Result<&'a str, String> {
        let s = self.peek();
        // IDL escapes identifiers that coincide with keywords using '_'.
        let id = s.strip_prefix('_').unwrap_or(s);
        if !ident(id) {
            return Err(format!("标识符无效 {s:?}"));
        }
        self.next()?;
        Ok(id)
    }
    fn scoped(&mut self) -> Result<Vec<&'a str>, String> {
        self.take("::");
        let mut path = vec![self.identifier()?];
        while self.take("::") {
            if path.len() >= MAX_DEPTH {
                return Err("限定名过长".into());
            }
            path.push(self.identifier()?);
        }
        Ok(path)
    }
    fn name(&self, scope: &[&str], id: &str) -> Result<String, String> {
        let (pkg, ty) = match scope {
            [] => (
                self.package
                    .ok_or("缺少包名，请填写消息类型或声明 module")?,
                id,
            ),
            [p] | [p, "msg"] => (*p, id),
            [p, "msg", "dds_"] => (*p, id.strip_suffix('_').unwrap_or(id)),
            _ => return Err(format!("不支持的消息命名空间 {}", scope.join("::"))),
        };
        type_name(&format!("{pkg}/{ty}"))
    }
    fn annotations(&mut self) -> Result<Annotations, String> {
        let mut out = Annotations::default();
        while self.take("@") {
            let tag = self.scoped()?.pop().unwrap();
            let args = if self.take("(") {
                let start = self.tokens;
                let mut depth = 1;
                while depth > 0 {
                    match self.next()? {
                        "(" => depth += 1,
                        ")" => depth -= 1,
                        _ => {}
                    }
                }
                &start[..start.len() - self.tokens.len() - 1]
            } else {
                &[][..]
            };
            let value = match args {
                [v] | ["value", "=", v] => *v,
                _ => "",
            };
            match tag {
                "id" => {
                    let id = number(value)
                        .filter(|n| *n < 1 << 28)
                        .ok_or("字段 @id 无效")?;
                    if out.id.replace(id).is_some() {
                        return Err("重复 @id".into());
                    }
                }
                "final" | "appendable" | "mutable" | "extensibility" => {
                    if tag != "extensibility" && !args.is_empty() {
                        return Err(format!("@{tag} 不接受参数"));
                    }
                    let kind = if tag == "extensibility" { value } else { tag };
                    let extent = match kind.to_ascii_lowercase().as_str() {
                        "final" => "final",
                        "appendable" => "appendable",
                        "mutable" => "mutable",
                        _ => return Err(format!("未知扩展性 {kind}")),
                    };
                    if out.extent.replace(extent).is_some() {
                        return Err("重复的扩展性注解".into());
                    }
                }
                "autoid" if value.eq_ignore_ascii_case("sequential") => {}
                "optional" if value.eq_ignore_ascii_case("false") => {}
                "autoid" | "hashid" | "optional" | "bit_bound" => {
                    return Err(format!("不支持 @{tag}"))
                }
                // ROS generates @verbatim, @default, @key, @unit, etc.
                _ => {}
            }
        }
        Ok(out)
    }

    fn declarations(&mut self, scope: &mut Vec<&'a str>) -> Result<(), String> {
        if scope.len() > MAX_DEPTH {
            return Err("module 嵌套过深".into());
        }
        while !self.tokens.is_empty() {
            if !scope.is_empty() && self.take("}") {
                return self.expect(";");
            }
            if scope.is_empty() && self.take("IDL:") {
                let marker = self.next()?;
                type_name(marker)?;
                self.package = marker.split('/').next();
                continue;
            }
            let ann = self.annotations()?;
            if ann.id.is_some() || (ann.extent.is_some() && self.peek() != "struct") {
                return Err("注解位置错误".into());
            }
            match self.next()? {
                "module" => {
                    scope.push(self.identifier()?);
                    self.expect("{")?;
                    self.declarations(scope)?;
                    scope.pop();
                }
                "const" => self.constant(scope)?,
                "typedef" => {
                    let base = self.spec(scope, false)?;
                    loop {
                        let id = self.identifier()?;
                        let key = self.name(scope, id)?;
                        let ty = self.array(&base, scope)?;
                        if self.blocks.contains_key(&key) || self.aliases.insert(key, ty).is_some()
                        {
                            return Err(format!("重复类型 {id}"));
                        }
                        if !self.take(",") {
                            break;
                        }
                    }
                    self.expect(";")?;
                }
                "struct" => {
                    let id = self.identifier()?;
                    let key = self.name(scope, id)?;
                    self.expect("{")?;
                    let body = self.members(scope, ann)?;
                    self.expect(";")?;
                    self.size += key.len() + body.len();
                    if self.size > MAX_SOURCE {
                        return Err("IDL 转换结果超过 1 MiB".into());
                    }
                    if self.aliases.contains_key(&key) || self.blocks.insert(key, body).is_some() {
                        return Err(format!("重复类型 {id}"));
                    }
                }
                other => return Err(format!("不支持的声明 {other:?}")),
            }
        }
        if scope.is_empty() {
            Ok(())
        } else {
            Err("module 缺少 }".into())
        }
    }

    fn constant(&mut self, scope: &[&str]) -> Result<(), String> {
        self.spec(scope, false)?;
        let id = self.identifier()?;
        self.expect("=")?;
        let value = self.next()?;
        if matches!(value, ";" | "}" | "{") {
            return Err("常量值无效".into());
        }
        if self.peek() == ";" {
            if let Some(n) = number(value) {
                let key = scope
                    .iter()
                    .copied()
                    .chain([id])
                    .collect::<Vec<_>>()
                    .join("::");
                self.constants.insert(key, n);
            }
        }
        while !self.take(";") {
            if matches!(self.next()?, "{" | "}") {
                return Err("常量缺少 ;".into());
            }
        }
        Ok(())
    }
    fn bound(&mut self, scope: &[&str]) -> Result<u32, String> {
        let n = if self.peek().starts_with(|c: char| c.is_ascii_digit()) {
            number(self.next()?)
        } else {
            let path = self.scoped()?.join("::");
            (0..=scope.len()).rev().find_map(|i| {
                let key = if i == 0 {
                    path.clone()
                } else {
                    format!("{}::{path}", scope[..i].join("::"))
                };
                self.constants.get(&key).copied()
            })
        };
        n.filter(|n| *n != 0)
            .ok_or_else(|| "长度必须是有效的正整数或整型常量".into())
    }

    fn spec(&mut self, scope: &[&str], in_sequence: bool) -> Result<String, String> {
        if self.take("sequence") {
            if in_sequence {
                return Err("不支持嵌套序列".into());
            }
            self.expect("<")?;
            let elem = self.spec(scope, true)?;
            if elem.contains('[') {
                return Err("不支持数组或序列的序列".into());
            }
            let bound = if self.take(",") {
                format!("<={}", self.bound(scope)?)
            } else {
                String::new()
            };
            self.expect(">")?;
            return Ok(format!("{elem}[{bound}]"));
        }
        if self.take("string") {
            if !self.take("<") {
                return Ok("string".into());
            }
            let n = self.bound(scope)?;
            self.expect(">")?;
            return Ok(format!("string<={n}"));
        }
        let unsigned = self.take("unsigned");
        if unsigned || matches!(self.peek(), "short" | "long") {
            let width = match self.next()? {
                "short" => 16,
                "long" if self.take("long") => 64,
                "long" => 32,
                _ => return Err("unsigned 后需要 short 或 long".into()),
            };
            return Ok(format!("{}int{width}", if unsigned { "u" } else { "" }));
        }
        let ty = match self.peek() {
            "boolean" | "bool" => "bool",
            "octet" | "byte" => "uint8",
            "float" => "float32",
            "double" => "float64",
            t @ ("char" | "int8" | "uint8" | "int16" | "uint16" | "int32" | "uint32" | "int64"
            | "uint64" | "float32" | "float64") => t,
            t @ ("map" | "wstring" | "wchar" | "any" | "fixed" | "union" | "enum" | "struct"
            | "void") => return Err(format!("不支持的类型 {t}")),
            _ => {
                let mut path = self.scoped()?;
                let id = path.pop().unwrap();
                let namespace = match path.as_slice() {
                    [] => scope,
                    ["msg"] if scope.ends_with(&["msg"]) => scope,
                    other => other,
                };
                let key = self.name(namespace, id)?;
                return Ok(self.aliases.get(&key).cloned().unwrap_or(key));
            }
        };
        self.next()?;
        Ok(ty.into())
    }

    fn array(&mut self, base: &str, scope: &[&str]) -> Result<String, String> {
        if !self.take("[") {
            return Ok(base.to_owned());
        }
        let n = self.bound(scope)?;
        self.expect("]")?;
        if base.contains('[') || self.peek() == "[" {
            return Err("不支持多维数组或序列数组".into());
        }
        Ok(format!("{base}[{n}]"))
    }

    fn members(&mut self, scope: &[&str], ann: Annotations) -> Result<String, String> {
        let mut body = String::new();
        if let Some(extent @ ("mutable" | "appendable")) = ann.extent {
            writeln!(body, "#@{extent}").unwrap();
        }
        let mut names = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut next_id = 0;
        while !self.take("}") {
            let ann = self.annotations()?;
            if ann.extent.is_some() {
                return Err("扩展性注解只能用于结构体".into());
            }
            if self.take("const") {
                self.constant(scope)?;
                continue;
            }
            let base = self.spec(scope, false)?;
            loop {
                let name = self.identifier()?;
                if !names.insert(name) {
                    return Err(format!("重复字段 {name}"));
                }
                let ty = self.array(&base, scope)?;
                self.fields += 1;
                if self.fields > MAX_FIELDS {
                    return Err("消息字段数量超限".into());
                }
                let id = ann.id.unwrap_or(next_id);
                if id >= 1 << 28 || !ids.insert(id) {
                    return Err("成员编号重复或超限".into());
                }
                next_id = id + 1;
                write!(body, "{ty} {name}").unwrap();
                if ann.id.is_some() {
                    write!(body, " #@id({id})").unwrap();
                }
                body.push('\n');
                if !self.take(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcap::ros2::{Channel, Choice, Definitions};

    fn channel(text: &str) -> Channel<'_> {
        Channel {
            id: 4,
            name: "demo/msg/Status",
            topic: "/state",
            embedded: Some(text),
        }
    }

    #[test]
    fn embedded_idl_schema_decodes_from_mcap_records() {
        use crate::mcap::{
            tests::{push_record, push_string},
            McapBag, MAGIC,
        };
        let source = "module demo { module msg { struct Status { unsigned long rpm; }; }; };";
        for encoding in ["ros2idl", "IDL"] {
            let mut bytes = MAGIC.to_vec();
            let mut schema = 1u16.to_le_bytes().to_vec();
            for item in ["demo/msg/Status", encoding, source] {
                push_string(&mut schema, item);
            }
            push_record(&mut bytes, 3, &schema);
            let mut channel = vec![1, 0, 1, 0];
            push_string(&mut channel, "/state");
            push_string(&mut channel, "cdr");
            channel.extend(0u32.to_le_bytes());
            push_record(&mut bytes, 4, &channel);
            let mut msg = vec![0; 22];
            msg[0] = 1;
            msg.extend([0, 1, 0, 0]);
            msg.extend(1500u32.to_le_bytes());
            push_record(&mut bytes, 5, &msg);
            let bag = McapBag::open(bytes);
            assert_eq!(bag.ros_channels().next().unwrap().embedded, Some(source));
            assert_eq!(bag.attributes(0).unwrap()["rpm"], 1500);
        }
    }

    #[test]
    fn generated_idl_bundle_decodes_arrays_aliases_and_bounds() {
        let source = r#"// generated from rosidl_adapter
            ========
            IDL: demo/msg/Status
            #include "motors/msg/Drive.idl"
            module demo { module msg {
                module Status_Constants {
                    const unsigned long COUNT = 2;
                    const string DESCRIPTION = "not a // comment; /* */";
                };
                typedef octet Pair[Status_Constants::COUNT];
                typedef sequence<::motors::msg::Drive, 2> Drives;
                @verbatim(language="comment", text="ignore \") /* ; } */")
                @final struct Status {
                    @key Pair bytes;
                    /* a /* b */ Drives drives;
                    @default(value="on") string<3> label;
                    boolean ready;
                };
            }; };
            ========
            IDL: motors/msg/Drive
            module motors { module msg { struct Drive { short rpm; }; }; };
        "#;
        let defs = Definitions::default();
        let ch = channel(source);
        let msg = defs.compile(&ch).unwrap().unwrap();
        let mut p = vec![
            0, 1, 0, 0, 5, 6, 0, 0, 2, 0, 0, 0, 255, 255, 10, 0, 3, 0, 0, 0, b'o', b'n', 0, 1,
        ];
        let v = msg.decode(&p, &[]).unwrap();
        assert_eq!(v["bytes[1]"], 6);
        assert_eq!(v["drives[0].rpm"], -1);
        assert_eq!(v["drives[1].rpm"], 10);
        assert_eq!(v["label"], "on");
        assert_eq!(v["ready"], true);
        p[8] = 3;
        assert!(msg.decode(&p, &[]).is_err());
        p[8] = 2;
        p[16] = 5;
        assert!(msg.decode(&p, &[]).is_err());
    }

    #[test]
    fn version_freezes_nested_extensibility_and_member_ids() {
        let src = "@appendable struct Status { Data child; }; @extensibility(MUTABLE) struct Data { @id(0xA) unsigned long value; long next; };";
        let ch = channel(src);
        let mut defs = Definitions::default();
        let embedded = defs.version(&ch, &Choice::Embedded).unwrap();
        assert_eq!(
            embedded.layout,
            [
                "#@appendable",
                "demo/msg/Data child",
                "MSG: demo/msg/Data",
                "#@mutable",
                "uint32 value #@id(10)",
                "int32 next"
            ]
        );
        let frozen = Choice::Frozen(embedded.layout.join("\n"));
        let bytes = [
            0, 9, 0, 0, 12, 0, 0, 0, 8, 0, 0, 0, 10, 0, 0, 32, 42, 0, 0, 0,
        ];
        defs.types
            .insert(ch.name.into(), "#@appendable\nData child".into());
        assert_eq!(
            defs.version(&ch, &Choice::Manual).unwrap().fingerprint,
            embedded.fingerprint
        );
        for changed in [
            src.replace("@appendable", "@final"),
            src.replace("0xA", "11"),
            src.replace("MUTABLE", "FINAL"),
        ] {
            defs.types.insert(ch.name.into(), changed);
            assert_ne!(
                defs.version(&ch, &Choice::Manual).unwrap().fingerprint,
                embedded.fingerprint
            );
        }
        let no_embedded = Channel {
            embedded: None,
            ..ch
        };
        assert_eq!(
            defs.version(&no_embedded, &frozen).unwrap().fingerprint,
            embedded.fingerprint
        );
        defs.bind(&no_embedded, true, frozen);
        let v = defs
            .compile(&no_embedded)
            .unwrap()
            .unwrap()
            .decode(&bytes, &[])
            .unwrap();
        assert_eq!(v["child.value"], 42);
    }

    #[test]
    fn primitives_and_qualified_types() {
        let src = "module demo { module msg { typedef unsigned long long Counter; struct Status {
            boolean flag; int8 i; uint8 u; unsigned short x, y[3]; long long z;
            float f; double d; ::demo::msg::Counter count; sequence<string<9>> labels;
            std_msgs::msg::Header header; sequence<octet> data; char _module;
        }; }; };";
        let msg = normalize("demo/Status", src).unwrap().unwrap();
        assert_eq!(msg,"bool flag\nint8 i\nuint8 u\nuint16 x\nuint16[3] y\nint64 z\nfloat32 f\nfloat64 d\nuint64 count\nstring<=9[] labels\nstd_msgs/msg/Header header\nuint8[] data\nchar module\n");
        assert!(Definitions::default().compile(&channel(src)).is_ok());
        assert!(normalize("demo/Status", "#@mutable\nuint32 x #@id(5)")
            .unwrap()
            .is_none());
    }

    #[test]
    fn malformed_or_unsupported_idl_is_rejected() {
        for src in [
            "struct Other {};",
            "module demo { struct Status { int32 a; };",
            "struct Status { uint32 x uint32 y; };",
            "struct Status { float x; double x; };",
            "struct Status { short data[0]; };",
            "struct Status { short data[1][2]; };",
            "struct Status { sequence<short,4294967296> data; };",
            "struct Status { string<0> name; };",
            "struct Status { sequence<sequence<uint8>> a; };",
            "struct Status { wstring label; };",
            "struct Status { @optional long missing; };",
            "struct Status { @id(1) short a; @id(1) short b; };",
            "struct Status { @id(268435456) short a; };",
            "struct Status { Unknown missing; };",
            "struct Status { Status loop; };",
            "struct Status {}; struct Status {};",
            "enum Color { Blue }; struct Status { Color color; };",
            "/* unclosed",
            "@verbatim(text=\"unclosed) struct Status {};",
        ] {
            assert!(
                Definitions::default().compile(&channel(src)).is_err(),
                "{src}"
            );
        }
        assert!(parse(&"module a {".repeat(MAX_DEPTH + 1), None).is_err());
        assert!(parse(&" ".repeat(MAX_SOURCE + 1), None).is_err());
    }
}
