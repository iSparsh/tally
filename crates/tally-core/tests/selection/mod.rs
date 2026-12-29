#[derive(Default)]
pub struct Selection {
    list: bool,
    exact: bool,
    ignored: bool,
    filters: Vec<String>,
    skipped: Vec<String>,
}

impl Selection {
    pub fn new() -> Self {
        let mut selection = Self::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--format" | "--color" | "--test-threads" | "--logfile" => {
                    args.next();
                }
                "--list" => selection.list = true,
                "--exact" => selection.exact = true,
                "--ignored" => selection.ignored = true,
                "--skip" => selection.skipped.extend(args.next()),
                _ if arg.starts_with("--skip=") => selection.skipped.push(arg[7..].to_owned()),
                _ if !arg.starts_with('-') => selection.filters.push(arg),
                _ => (),
            }
        }
        selection
    }

    pub fn run(&self, name: &str) -> bool {
        let matches = |filter: &String| {
            if self.exact {
                name == filter
            } else {
                name.contains(filter)
            }
        };
        if self.ignored
            || self.skipped.iter().any(matches)
            || (!self.filters.is_empty() && !self.filters.iter().any(matches))
        {
            return false;
        }
        if self.list {
            println!("{name}: test");
        }
        !self.list
    }
}
