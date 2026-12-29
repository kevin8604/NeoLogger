use super::*;
#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Choice {
    #[default]
    Auto,
    Embedded,
    Directory,
    Manual,
    Frozen(String),
}
impl Choice {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Embedded => "录包内嵌",
            Self::Manual => "手动定义",
            Self::Directory => "消息目录",
            Self::Frozen(_) => "固定版本",
        }
    }
}
pub struct Version {
    pub source: Choice,
    pub fingerprint: String,
    pub text: String,
    pub layout: Vec<String>,
}
impl Channel<'_> {
    fn key(&self, channel: bool) -> String {
        if channel || self.name.is_empty() {
            format!("ch/{}/{}/{}", self.id, self.name, self.topic)
        } else {
            format!("type/{}", self.name)
        }
    }
}
type Resolved<'a> = Option<(Arc<Message>, Builder<'a>)>;
impl Definitions {
    pub fn choice(&self, ch: &Channel<'_>) -> &Choice {
        let Some(set) = self.bindings.get(&self.file) else {
            return &Choice::Auto;
        };
        set.get(&ch.key(true))
            .or_else(|| set.get(&ch.key(false)))
            .unwrap_or(&Choice::Auto)
    }
    pub fn bind(&mut self, ch: &Channel<'_>, channel: bool, choice: Choice) {
        let set = self.bindings.entry(self.file.clone()).or_default();
        if !channel {
            set.remove(&ch.key(true));
        }
        if choice == Choice::Auto {
            set.remove(&ch.key(channel));
        } else {
            set.insert(ch.key(channel), choice);
        }
        if set.is_empty() {
            self.bindings.remove(&self.file);
        }
    }
    pub fn scoped(self: &Arc<Self>, path: &std::path::Path) -> Arc<Self> {
        let file = path.to_string_lossy();
        if self.file == file || (self.file.is_empty() && !self.bindings.contains_key(file.as_ref()))
        {
            return self.clone();
        }
        Arc::new(Self {
            file: file.into_owned(),
            ..(**self).clone()
        })
    }
    fn canonical(&self, ch: &Channel<'_>) -> Result<Option<String>, String> {
        match type_name(ch.name) {
            Ok(name) => Ok(Some(name)),
            Err(e) => match self.topics.get(ch.topic) {
                Some(name) => type_name(name).map(Some),
                None if ch.embedded.is_none() => Ok(None),
                None => Err(e),
            },
        }
    }
    fn source_for<'a>(
        &'a self,
        ch: &Channel<'a>,
        name: &str,
        choice: &'a Choice,
    ) -> Option<&'a str> {
        match choice {
            Choice::Auto => None,
            Choice::Frozen(s) => Some(s),
            Choice::Directory => self.directory.get(name).map(String::as_str),
            Choice::Manual => self.types.get(name).map(String::as_str),
            Choice::Embedded => ch.embedded,
        }
    }
    pub fn active(&self, ch: &Channel<'_>) -> Choice {
        let Ok(Some(name)) = self.canonical(ch) else {
            return Choice::Auto;
        };
        match self.choice(ch) {
            Choice::Auto if self.types.contains_key(&name) => Choice::Manual,
            Choice::Auto
                if ch.embedded.is_some() && self.resolve(ch, &Choice::Embedded).is_ok() =>
            {
                Choice::Embedded
            }
            Choice::Auto if self.directory.contains_key(&name) => Choice::Directory,
            Choice::Auto if ch.embedded.is_some() => Choice::Embedded,
            Choice::Directory if !self.directory.contains_key(&name) && ch.embedded.is_some() => {
                Choice::Embedded
            }
            c => c.clone(),
        }
    }
    pub(super) fn resolve<'a>(
        &'a self,
        ch: &Channel<'a>,
        choice: &'a Choice,
    ) -> Result<Resolved<'a>, String> {
        let Some(name) = self.canonical(ch)? else {
            return Ok(None);
        };
        if *choice == Choice::Auto {
            if self.types.contains_key(&name) {
                return self.resolve(ch, &Choice::Manual);
            }
            if ch.embedded.is_some() {
                let result = self.resolve(ch, &Choice::Embedded);
                if result.is_ok() || !self.directory.contains_key(&name) {
                    return result;
                }
            }
            if self.directory.contains_key(&name) {
                return self.resolve(ch, &Choice::Directory);
            }
            return Ok(None);
        }
        let Some(source) = self.source_for(ch, &name, choice) else {
            if *choice == Choice::Directory && ch.embedded.is_some() {
                return self.resolve(ch, &Choice::Embedded);
            }
            return Err(format!("缺少{} · {name}", choice.label()));
        };
        let mut b = Builder::new(self);
        b.add(&name, source)?;
        if matches!(choice, Choice::Directory | Choice::Manual) {
            if let Some(text) = ch.embedded {
                let mut recorded = Builder::new(self);
                if recorded.add(&name, text).is_ok() {
                    for (ty, block) in recorded.blocks {
                        if ty != name && self.source(&ty).is_none() {
                            b.blocks.entry(ty).or_insert(block);
                        }
                    }
                }
            }
        }
        let message = b.message(&name, 0)?;
        Ok(Some((message, b)))
    }
    /// Stable layout identifier including dependency names, fields and their order.
    pub fn version(&self, ch: &Channel<'_>, choice: &Choice) -> Result<Version, String> {
        let name = self.canonical(ch)?.ok_or("缺少类型名")?;
        let text = self
            .source_for(ch, &name, choice)
            .ok_or("缺少定义")?
            .to_string();
        let (_, b) = self.resolve(ch, choice)?.ok_or("缺少定义")?;
        let mut layout = vec![];
        // Compare resolved types, so local .msg names and fully scoped IDL
        // references to the same structure also freeze to the same layout.
        let names: HashMap<_, _> = b
            .compiled
            .iter()
            .map(|(ty, msg)| (Arc::as_ptr(msg), ty))
            .collect();
        for ty in std::iter::once(&name).chain(b.compiled.keys().filter(|t| *t != &name)) {
            if ty != &name {
                layout.push(format!("MSG: {ty}"));
            }
            let message = &b.compiled[ty];
            match message.2 {
                Extent::Appendable => layout.push("#@appendable".into()),
                Extent::Mutable => layout.push("#@mutable".into()),
                Extent::Final => {}
            }
            let mut next_id = 0;
            for f in &message.0 {
                let mut line = match &f.kind {
                    Kind::Nested(child) => {
                        let suffix = f.spec.find('[').map_or("", |i| &f.spec[i..]);
                        format!("{}{suffix} {}", names[&Arc::as_ptr(child)], f.name)
                    }
                    _ => format!("{} {}", f.spec, f.name),
                };
                if f.id != next_id {
                    line.push_str(&format!(" #@id({})", f.id));
                }
                next_id = f.id + 1;
                layout.push(line);
            }
        }
        let mut hash = 0xcbf29ce484222325u64;
        for byte in format!("{name}\n{}", layout.join("\n")).bytes() {
            hash = (hash ^ byte as u64).wrapping_mul(0x100000001b3);
        }
        Ok(Version {
            source: choice.clone(),
            fingerprint: format!("{hash:016x}"),
            text,
            layout,
        })
    }
}
impl McapBag {
    pub fn ros_source(&self, id: u16) -> Result<String, String> {
        let ch = self.ros_channel(id).ok_or("不是 CDR 通道")?;
        let state = self.ros2.state.read().unwrap();
        let defs = &state.definitions;
        let active = defs.active(&ch);
        if active == Choice::Auto {
            return Err("缺少 .msg 或 .idl 定义".into());
        }
        let v = defs.version(&ch, &active)?;
        Ok(format!("{} · {}", active.label(), v.fingerprint))
    }
    pub fn channel_lines(&self, id: u16) -> impl Iterator<Item = usize> + '_ {
        let index = self.channel_ids.get(&id).copied();
        let topic = self
            .schema_channels
            .get(&id)
            .map_or("", |ch| ch.topic.as_str());
        self.topic_lines(topic).filter(move |&i| {
            Some(self.slots[i].channel) == index
                && self.payload_kind(i) == Some(McapPayloadKind::Message)
        })
    }
}
