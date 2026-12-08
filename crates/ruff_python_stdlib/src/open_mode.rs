bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct OpenMode: u8 {
        #[doc = " `r`"]
        const READ = 1 << 0;
        #[doc = " `w`"]
        const WRITE = 1 << 1;
        #[doc = " `a`"]
        const APPEND = 1 << 2;
        #[doc = " `x`"]
        const CREATE = 1 << 3;
        #[doc = " `b`"]
        const BINARY = 1 << 4;
        #[doc = " `t`"]
        const TEXT = 1 << 5;
        #[doc = " `+`"]
        const PLUS = 1 << 6;
        #[doc = " `U`"]
        const UNIVERSAL_NEWLINES = 1 << 7;
    }
}

impl OpenMode {
    pub fn from_chars(chars: impl Iterator<Item = char>) -> Result<Self, String> {
        let mut open_mode = OpenMode::empty();
        for c in chars {
            let flag = OpenMode::try_from(c)?;
            if flag.intersects(open_mode) {
                return Err(format!("Open mode contains duplicate flag: `{c}`"));
            }
            open_mode.insert(flag);
        }

        if open_mode.contains(OpenMode::TEXT | OpenMode::BINARY) {
            return Err(
                "Open mode cannot contain both text (`t`) and binary (`b`) flags".to_string(),
            );
        }

        if open_mode.contains(OpenMode::UNIVERSAL_NEWLINES)
            && open_mode.intersects(OpenMode::WRITE | OpenMode::APPEND | OpenMode::CREATE)
        {
            return Err(
                "Open mode cannot contain the universal newlines (`U`) flag \
                    with write (`w`), append (`a`), or create (`x`) flags"
                    .to_string(),
            );
        }

        if [
            OpenMode::READ | OpenMode::UNIVERSAL_NEWLINES,
            OpenMode::WRITE,
            OpenMode::CREATE,
            OpenMode::APPEND,
        ]
        .into_iter()
        .filter(|flag| open_mode.intersects(*flag))
        .count()
            != 1
        {
            return Err(
                "Open mode must contain exactly one of the following flags: \
                    read (`r`), write (`w`), create (`x`), or append (`a`)"
                    .to_string(),
            );
        }

        Ok(open_mode)
    }

    #[must_use]
    pub fn reduce(self) -> Self {
        let mut open_mode = self;

        open_mode.remove(Self::TEXT);

        open_mode.remove(Self::UNIVERSAL_NEWLINES);

        if open_mode.intersects(Self::BINARY | Self::PLUS) {
            if !open_mode.intersects(Self::WRITE | Self::CREATE | Self::APPEND) {
                open_mode.insert(Self::READ);
            }
        } else {
            open_mode.remove(Self::READ);
        }

        open_mode
    }
}

impl std::fmt::Display for OpenMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.contains(OpenMode::READ) {
            write!(f, "r")?;
        }
        if self.contains(OpenMode::WRITE) {
            write!(f, "w")?;
        }
        if self.contains(OpenMode::APPEND) {
            write!(f, "a")?;
        }
        if self.contains(OpenMode::CREATE) {
            write!(f, "x")?;
        }
        if self.contains(OpenMode::UNIVERSAL_NEWLINES) {
            write!(f, "U")?;
        }
        if self.contains(OpenMode::BINARY) {
            write!(f, "b")?;
        }
        if self.contains(OpenMode::TEXT) {
            write!(f, "t")?;
        }
        if self.contains(OpenMode::PLUS) {
            write!(f, "+")?;
        }
        Ok(())
    }
}

impl TryFrom<char> for OpenMode {
    type Error = String;

    fn try_from(value: char) -> Result<Self, Self::Error> {
        match value {
            'r' => Ok(Self::READ),
            'w' => Ok(Self::WRITE),
            'a' => Ok(Self::APPEND),
            'x' => Ok(Self::CREATE),
            'b' => Ok(Self::BINARY),
            't' => Ok(Self::TEXT),
            '+' => Ok(Self::PLUS),
            'U' => Ok(Self::UNIVERSAL_NEWLINES),
            _ => Err(format!("Invalid open mode flag: `{value}`")),
        }
    }
}

impl TryFrom<&str> for OpenMode {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        OpenMode::from_chars(value.chars())
    }
}
