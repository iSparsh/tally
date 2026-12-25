use std::sync::Arc;

const MAX_ROWS: usize = 200;
const MAX_COLUMNS: usize = 24;
const MAX_CELL: usize = 32;
const GAP: &str = "  ";
const ELLIPSIS: char = '…';

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub header: Arc<str>,
    pub rows: Arc<[Arc<str>]>,
    pub cut: bool,
}

fn delimiter(name: &str, text: &str) -> Option<char> {
    let (_, extension) = name.rsplit_once('.')?;
    if extension.eq_ignore_ascii_case("tsv") {
        return Some('\t');
    }
    if !extension.eq_ignore_ascii_case("csv") {
        return None;
    }
    let first = text.lines().next().unwrap_or_default();
    let count = |wanted| first.matches(wanted).count();
    Some(if count(';') > count(',') { ';' } else { ',' })
}

struct Records {
    rows: Vec<Vec<String>>,
    cut: bool,
}

fn records(text: &str, delimiter: char) -> Records {
    let mut found = Records {
        rows: Vec::new(),
        cut: false,
    };
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut length = 0;
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                push(&mut cell, &mut length, '"');
            }
            '"' if quoted => quoted = false,
            '"' if length == 0 => quoted = true,
            '\r' if !quoted && chars.peek() == Some(&'\n') => {}
            '\n' if !quoted => {
                end_cell(&mut row, &mut cell, &mut length, &mut found.cut);
                found.rows.push(std::mem::take(&mut row));
                if found.rows.len() > MAX_ROWS {
                    break;
                }
            }
            c if c == delimiter && !quoted => {
                end_cell(&mut row, &mut cell, &mut length, &mut found.cut);
            }
            c => push(&mut cell, &mut length, if c.is_control() { ' ' } else { c }),
        }
    }
    if length > 0 || !row.is_empty() {
        end_cell(&mut row, &mut cell, &mut length, &mut found.cut);
        found.rows.push(row);
    }
    if found.rows.len() > MAX_ROWS {
        found.rows.truncate(MAX_ROWS);
        found.cut = true;
    }
    found
}

fn push(cell: &mut String, length: &mut usize, c: char) {
    *length += 1;
    if *length <= MAX_CELL {
        cell.push(c);
    } else if *length == MAX_CELL + 1 {
        cell.pop();
        cell.push(ELLIPSIS);
    }
}

fn end_cell(row: &mut Vec<String>, cell: &mut String, length: &mut usize, cut: &mut bool) {
    *length = 0;
    if row.len() < MAX_COLUMNS {
        row.push(std::mem::take(cell));
    } else {
        cell.clear();
        *cut = true;
    }
}

fn aligned(row: &[String], widths: &[usize]) -> Arc<str> {
    let mut line = String::new();
    for (at, width) in widths.iter().enumerate() {
        let cell = row.get(at).map_or("", String::as_str);
        if at > 0 {
            line.push_str(GAP);
        }
        line.push_str(cell);
        line.extend(std::iter::repeat_n(' ', width - cell.chars().count()));
    }
    line.truncate(line.trim_end().len());
    line.into()
}

pub fn read(name: &str, text: &str, cut: bool) -> Option<Table> {
    let delimiter = delimiter(name, text)?;
    let found = records(text, delimiter);
    let columns = found.rows.iter().map(Vec::len).max()?;
    let widths: Vec<usize> = (0..columns)
        .map(|at| {
            found
                .rows
                .iter()
                .filter_map(|row| row.get(at))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut lines = found.rows.iter().map(|row| aligned(row, &widths));
    Some(Table {
        header: lines.next()?,
        rows: lines.collect(),
        cut: cut || found.cut,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up_and_quoted_cells_stay_whole() {
        let table = read(
            "a.csv",
            "name,note,n\r\n\"Smith, Jo\",\"said \"\"hi\"\"\",1\nBo,,22\n",
            false,
        )
        .unwrap();
        assert_eq!(&*table.header, "name       note       n");
        assert_eq!(&*table.rows[0], "Smith, Jo  said \"hi\"  1");
        assert_eq!(&*table.rows[1], "Bo                    22");
        assert!(!table.cut);
    }

    #[test]
    fn huge_and_broken_tables_stay_bounded() {
        let wide = ["x"; 100].join("\t");
        let tall = format!("{wide}\n").repeat(1000);
        let table = read("big.tsv", &tall, false).unwrap();
        assert!(table.cut);
        assert_eq!(table.rows.len(), MAX_ROWS - 1);
        assert_eq!(table.header.matches('x').count(), MAX_COLUMNS);
        let open = format!("a,b\n\"{}", "never closed\n".repeat(10_000));
        let table = read("open.csv", &open, false).unwrap();
        assert!(table.rows[0].chars().count() <= MAX_CELL);
        assert!(read("empty.csv", "", false).is_none());
        assert!(read("notes.txt", "a,b", false).is_none());
    }
}
