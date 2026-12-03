//! Names and expressions read back out of `CREATE TABLE` text, for engines whose catalog does
//! not keep them (SQLite and Turso).

fn captured_name(c: &regex::Captures<'_>) -> Option<String> {
    (1..=4).find_map(|n| c.get(n).map(|m| m.as_str().to_owned()))
}

const CONSTRAINT: &str = r#"\bCONSTRAINT\s+(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([^\s(]+))\s+"#;

/// The name a `CONSTRAINT name <kind>` clause gives, e.g. for `PRIMARY KEY`.
pub fn constraint_name(ddl: &str, kind: &str) -> Option<String> {
    let re =
        regex::Regex::new(&format!(r"(?i){CONSTRAINT}{}\b", kind.replace(' ', r"\s+"))).ok()?;
    captured_name(&re.captures(ddl)?)
}

/// The name of the declared `UNIQUE` constraint over exactly `fields` (empty when unnamed), or
/// `None` when the index behind it was not declared as one.
///
/// The relational reference publishes only declared unique constraints it recognizes;
/// automatic indexes are not all emitted as graph constraints.
pub fn reflected_unique(ddl: &str, fields: &[String]) -> Option<String> {
    let table = regex::Regex::new(&format!(r"(?i)(?:{CONSTRAINT})?\bUNIQUE\s*\(([^)]*)\)")).ok()?;
    for candidate in table.captures_iter(ddl) {
        if candidate[5]
            .split(',')
            .map(|s| s.trim().trim_matches(['"', '`', '[', ']']))
            .eq(fields.iter().map(String::as_str))
        {
            return Some(captured_name(&candidate).unwrap_or_default());
        }
    }
    let [field] = fields else {
        return None;
    };
    let field = regex::escape(field);
    let pattern = format!(r#"(?i)[,(][\t ]*"?{field}"?[\t ]+\w+(?:[\t ]+\w+)*?[\t ]+UNIQUE\b"#);
    regex::Regex::new(&pattern)
        .ok()?
        .is_match(ddl)
        .then(String::new)
}

/// The name of the `FOREIGN KEY` constraint over exactly `fields`.
pub fn fk_constraint_name(ddl: &str, fields: &[String]) -> Option<String> {
    let re = regex::Regex::new(&format!(r"(?i){CONSTRAINT}FOREIGN\s+KEY\s*\(([^)]*)\)")).ok()?;
    let c = re.captures_iter(ddl).find(|c| {
        c[5].split(',')
            .map(|s| s.trim().trim_matches(['"', '`', '[', ']']))
            .eq(fields.iter().map(String::as_str))
    })?;
    captured_name(&c)
}

/// The expression of generated column `name` (`name ... AS (expression)`).
pub fn computed_sql(ddl: &str, name: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(
        r#"(?i)[,(]\s*"?{}"?\s+[^,]*?\bAS\s*\("#,
        regex::escape(name)
    ))
    .ok()?;
    expression(&ddl[re.find(ddl)?.end()..])
}

/// Every `CHECK` constraint: its name (empty when unnamed) and its expression.
pub fn check_constraints(ddl: &str) -> Vec<(String, String)> {
    let Ok(re) = regex::Regex::new(&format!(r"(?i)(?:{CONSTRAINT})?\bCHECK\s*\(")) else {
        return Vec::new();
    };
    re.captures_iter(ddl)
        .filter_map(|c| {
            Some((
                captured_name(&c).unwrap_or_default(),
                expression(&ddl[c.get(0)?.end()..])?,
            ))
        })
        .collect()
}

/// The text up to the parenthesis that closes one already open, skipping quoted text.
pub fn expression(body: &str) -> Option<String> {
    let mut depth = 1;
    let mut quote = None;
    for (i, c) in body.char_indices() {
        if quote.is_some() {
            if quote == Some(c) {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(body[..i].trim().into());
                }
            }
            _ => (),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const DDL: &str = r#"CREATE TABLE "t" (
        id INTEGER, code TEXT UNIQUE, total REAL AS (price * (1 + tax)),
        CONSTRAINT "pk_t" PRIMARY KEY (id),
        CONSTRAINT [fk_owner] FOREIGN KEY (owner_id) REFERENCES owners(id),
        CONSTRAINT positive CHECK (price > 0), CHECK (tax >= 0),
        CONSTRAINT uq_pair UNIQUE (a, "b")
    )"#;

    #[test]
    fn reads_names_and_expressions_back_from_ddl() {
        let fields = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        assert_eq!(constraint_name(DDL, "PRIMARY KEY").as_deref(), Some("pk_t"));
        assert_eq!(
            fk_constraint_name(DDL, &fields(&["owner_id"])).as_deref(),
            Some("fk_owner")
        );
        assert_eq!(
            reflected_unique(DDL, &fields(&["a", "b"])).as_deref(),
            Some("uq_pair")
        );
        assert_eq!(
            reflected_unique(DDL, &fields(&["code"])).as_deref(),
            Some("")
        );
        assert_eq!(reflected_unique(DDL, &fields(&["id"])), None);
        assert_eq!(
            computed_sql(DDL, "total").as_deref(),
            Some("price * (1 + tax)")
        );
        assert_eq!(
            check_constraints(DDL),
            [
                ("positive".into(), "price > 0".into()),
                (String::new(), "tax >= 0".into())
            ]
        );
        assert_eq!(expression("a = ')' ) rest").as_deref(), Some("a = ')'"));
    }
}
