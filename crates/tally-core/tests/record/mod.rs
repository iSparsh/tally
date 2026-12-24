const MARK: char = '\t';

pub fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.rsplit_once(MARK).map_or(line, |(line, _)| line))
        .map(str::to_owned)
        .collect()
}

pub fn checked(lines: &[String]) -> String {
    let mut check = crc32fast::Hasher::new();
    let mut text = String::new();
    for (index, line) in lines.iter().enumerate() {
        check.update(line.as_bytes());
        text += line;
        if index > 0 {
            text += &format!("{MARK}{:08x}", check.clone().finalize());
        }
        text.push('\n');
    }
    text
}
