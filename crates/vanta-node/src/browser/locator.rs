use super::args::invalid;
use serde_json::{Value, json};
use vanta_proto::VantaError;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Target {
    Ref(Value),

    Semantic {
        locator: Value,

        fallback: Option<String>,
    },

    Query {
        list: String,
        index: usize,
    },
}

pub(super) fn parse_target(input: &str) -> Result<Target, VantaError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(invalid("locator cannot be empty"));
    }
    if let Some((head, tail)) = input.rsplit_once(">>")
        && let Some(index) = tail.trim().strip_prefix("nth=")
    {
        let index: usize = index
            .trim()
            .parse()
            .map_err(|_| invalid(format!("invalid nth index in locator: '{input}'")))?;
        return Ok(match parse_target(head)? {
            Target::Query { list, .. } => Target::Query { list, index },
            Target::Ref(_) => return Err(invalid("a ref names one element; drop '>> nth='")),
            Target::Semantic { locator, .. } => Target::Semantic {
                locator: json!({ "Nth": { "inner": locator, "index": index } }),
                fallback: None,
            },
        });
    }
    if let Some(digits) = input.strip_prefix("@e") {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid(format!("malformed ref '{input}'")));
        }
        return Ok(Target::Ref(json!({ "Ref": input })));
    }
    if input.starts_with("//") {
        return Ok(xpath(input));
    }
    if let Some((kind, value)) = input.split_once('=')
        && let Some(target) = by_kind(kind.trim(), value)?
    {
        return Ok(target);
    }
    if looks_like_css(input) {
        return Ok(css(input));
    }
    semantic_text("text", input)
}

pub(super) fn by_kind(kind: &str, value: &str) -> Result<Option<Target>, VantaError> {
    Ok(Some(match kind {
        "css" | "selector" => css(value.trim()),
        "xpath" => xpath(value.trim()),
        "role" => role(value.trim())?,
        "text" | "label" | "placeholder" => semantic_text(kind, value)?,

        "testid" => attribute("data-testid", &unquote(value).0, true),
        "alt" | "title" => {
            let (value, exact) = unquote(value);
            attribute(kind, &value, exact)
        }
        _ => return Ok(None),
    }))
}

pub(super) fn role_named(role: &str, name: Option<&str>, exact: bool) -> Target {
    Target::Semantic {
        locator: json!({ "Role": { "role": role, "name": name, "exact": exact } }),
        fallback: None,
    }
}

fn role(value: &str) -> Result<Target, VantaError> {
    let Some((role, attribute)) = value.split_once('[') else {
        if value.is_empty() {
            return Err(invalid("role locator requires a role name"));
        }
        return Ok(role_named(value, None, false));
    };
    let name = attribute
        .trim()
        .strip_suffix(']')
        .and_then(|attribute| attribute.trim().strip_prefix("name="))
        .ok_or_else(|| invalid(format!("expected role[name=...], got 'role={value}'")))?;
    let (name, exact) = unquote(name);
    Ok(role_named(role.trim(), Some(&name), exact))
}

fn semantic_text(kind: &str, value: &str) -> Result<Target, VantaError> {
    let (value, exact) = unquote(value);
    if value.is_empty() {
        return Err(invalid(format!("{kind} locator cannot be empty")));
    }
    let (locator, fallback) = match kind {
        "label" => (json!({ "Label": { "label": value, "exact": exact } }), None),
        "placeholder" => {
            let list = css_list(&attribute_selector("placeholder", &value, exact));
            (
                json!({ "Placeholder": { "placeholder": value, "exact": exact } }),
                Some(list),
            )
        }
        _ => (json!({ "Text": { "text": value, "exact": exact } }), None),
    };
    Ok(Target::Semantic { locator, fallback })
}

fn css_list(selector: &str) -> String {
    format!("document.querySelectorAll({})", json!(selector))
}

fn css(selector: &str) -> Target {
    Target::Query {
        list: css_list(selector),
        index: 0,
    }
}

fn attribute(name: &str, value: &str, exact: bool) -> Target {
    css(&attribute_selector(name, value, exact))
}

fn attribute_selector(name: &str, value: &str, exact: bool) -> String {
    let operator = if exact { "=" } else { "*=" };

    let quoted = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("[{name}{operator}\"{quoted}\"]")
}

fn xpath(expression: &str) -> Target {
    Target::Query {
        list: format!(
            "(()=>{{const r=document.evaluate({},document,null,XPathResult.ORDERED_NODE_SNAPSHOT_TYPE,null);\
             return Array.from({{length:r.snapshotLength}},(_,i)=>r.snapshotItem(i))}})()",
            json!(expression)
        ),
        index: 0,
    }
}

fn unquote(raw: &str) -> (String, bool) {
    let raw = raw.trim();
    for quote in ['"', '\''] {
        if raw.len() >= 2
            && let Some(inner) = raw
                .strip_prefix(quote)
                .and_then(|raw| raw.strip_suffix(quote))
        {
            return (inner.to_owned(), true);
        }
    }
    (raw.to_owned(), false)
}

fn looks_like_css(input: &str) -> bool {
    let mut compounds = Vec::new();
    let mut current = String::new();
    let mut nesting = 0usize;
    let mut quote = None;
    for ch in input.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => {}
            None if nesting > 0 && matches!(ch, '"' | '\'') => quote = Some(ch),
            None if matches!(ch, '[' | '(') => nesting += 1,
            None if matches!(ch, ']' | ')') => match nesting.checked_sub(1) {
                Some(outer) => nesting = outer,
                None => return false,
            },
            None if nesting == 0 && (ch.is_whitespace() || ">+~,".contains(ch)) => {
                compounds.push(std::mem::take(&mut current));
                continue;
            }
            None => {}
        }
        current.push(ch);
    }
    compounds.push(current);
    let mut compounds = compounds.iter().filter(|c| !c.is_empty()).peekable();
    nesting == 0
        && quote.is_none()
        && compounds.peek().is_some()
        && compounds.all(|c| is_compound(c))
}

fn is_compound(compound: &str) -> bool {
    let end = compound
        .find(['#', '.', '[', ':'])
        .unwrap_or(compound.len());
    let (tag, rest) = compound.split_at(end);
    let tag_ok = tag.is_empty() || tag == "*" || is_tag(tag);
    let rest_ok = match rest.strip_prefix(['#', '.', ':']) {
        Some(name) => name
            .trim_start_matches([':', '-'])
            .starts_with(|c: char| c.is_alphabetic() || c == '_' || c == '\\'),
        None => rest.is_empty() || rest.starts_with('['),
    };
    tag_ok && rest_ok && !(tag.is_empty() && rest.is_empty())
}

fn is_tag(name: &str) -> bool {
    const TAGS: &[&str] = &[
        "a",
        "abbr",
        "address",
        "area",
        "article",
        "aside",
        "audio",
        "b",
        "blockquote",
        "body",
        "br",
        "button",
        "canvas",
        "caption",
        "cite",
        "code",
        "col",
        "colgroup",
        "data",
        "datalist",
        "dd",
        "del",
        "details",
        "dfn",
        "dialog",
        "div",
        "dl",
        "dt",
        "em",
        "embed",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "head",
        "header",
        "hr",
        "html",
        "i",
        "iframe",
        "img",
        "input",
        "ins",
        "kbd",
        "label",
        "legend",
        "li",
        "link",
        "main",
        "map",
        "mark",
        "menu",
        "meta",
        "meter",
        "nav",
        "object",
        "ol",
        "optgroup",
        "option",
        "output",
        "p",
        "path",
        "picture",
        "pre",
        "progress",
        "q",
        "s",
        "samp",
        "script",
        "section",
        "select",
        "small",
        "source",
        "span",
        "strong",
        "style",
        "sub",
        "summary",
        "sup",
        "svg",
        "table",
        "tbody",
        "td",
        "template",
        "textarea",
        "tfoot",
        "th",
        "thead",
        "time",
        "title",
        "tr",
        "u",
        "ul",
        "var",
        "video",
    ];
    TAGS.contains(&name)
        || (name.contains('-')
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_told_apart_from_text() {
        for css in [
            "#name",
            ".btn-primary",
            "button",
            "input[name=\"first name\"]",
            "form > input.large:not([disabled])",
            "ul li:nth-child(2)",
            "[data-id='1']",
            "my-widget",
            "h1, h2",
        ] {
            assert!(looks_like_css(css), "{css}");
        }
        for text in [
            "Count: 0",
            "Sign in",
            "example.com",
            "#1 choice",
            "v1.2",
            "Submit",
            "3 > 2",
        ] {
            assert!(!looks_like_css(text), "{text}");
        }
    }

    #[test]
    fn targets_parse_by_form() {
        assert_eq!(
            parse_target("@e12").unwrap(),
            Target::Ref(json!({ "Ref": "@e12" }))
        );
        assert!(parse_target("@ex").is_err());
        assert_eq!(
            parse_target("role=button[name=\"Go\"]").unwrap(),
            role_named("button", Some("Go"), true)
        );
        assert_eq!(
            parse_target("li >> nth=2").unwrap(),
            Target::Query {
                list: "document.querySelectorAll(\"li\")".into(),
                index: 2
            }
        );

        assert!(matches!(
            parse_target("a[href=x]").unwrap(),
            Target::Query { .. }
        ));
        assert!(matches!(
            parse_target("Sign in").unwrap(),
            Target::Semantic { .. }
        ));
    }
}
