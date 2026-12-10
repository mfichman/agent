use super::clip;
use anyhow::{bail, Context, Result};
use html5ever::{parse_document, tendril::TendrilSink};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{collections::HashSet, io::Read, time::Duration};
use url::Url;

const ENDPOINT: &str = "https://html.duckduckgo.com/html/";
const RESPONSE_LIMIT: u64 = 1024 * 1024;
const VERIFICATION: &str = "DuckDuckGo requires human verification; try searching in a browser";

pub(super) fn web_search(query: &str, count: Option<&Value>) -> Result<String> {
    let query = query.trim();
    if query.is_empty() || query.len() > 400 || query.split_whitespace().count() > 50 {
        bail!("Web search needs a query of 1–400 bytes and at most 50 words");
    }
    let count = match count {
        None => 5,
        Some(value) => value.as_u64().filter(|n| (1..=10).contains(n)).context("Count must be 1–10")?,
    };
    search(ENDPOINT, query, count as usize)
}

fn search(endpoint: &str, query: &str, count: usize) -> Result<String> {
    let http = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let response = http
        .get(endpoint)
        .query(&[("q", query)])
        .header("Accept", "text/html")
        .send()
        .map_err(reqwest::Error::without_url)
        .context("Could not reach DuckDuckGo")?;
    match response.status().as_u16() {
        200 => {}
        202 => bail!(VERIFICATION),
        429 => bail!("DuckDuckGo rate-limited the search; try again later"),
        _ => bail!("DuckDuckGo returned HTTP {}", response.status()),
    }
    let mut bytes = Vec::new();
    response.take(RESPONSE_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RESPONSE_LIMIT {
        bail!("DuckDuckGo response exceeds 1 MiB");
    }
    parse(&String::from_utf8_lossy(&bytes), count)
}

fn parse(html: &str, count: usize) -> Result<String> {
    let dom = parse_document(RcDom::default(), Default::default()).one(html);
    let base = Url::parse(ENDPOINT)?;
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut empty = false;
    for node in walk(&dom.document) {
        if has_class(&node, "anomaly-modal")
            || attribute(&node, "id", |id| id == "challenge-form").unwrap_or(false)
        {
            bail!(VERIFICATION);
        }
        empty |= has_class(&node, "no-results") || has_class(&node, "no-results__container");
        if !has_class(&node, "result") || has_class(&node, "result--ad") || results.len() == count {
            continue;
        }
        let Some(link) = walk(&node).find(|n| has_class(n, "result__a")) else { continue };
        let Some(url) = attribute(&link, "href", |href| result_url(&base, href)).flatten() else { continue };
        let title = plain_text(&link, 240);
        if title.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let snippet = walk(&node)
            .find(|n| has_class(n, "result__snippet"))
            .map(|n| plain_text(&n, 650))
            .unwrap_or_default();
        results.push(json!({"title":title,"url":url.as_str(),"snippet":snippet}));
    }
    if results.is_empty() && !empty {
        bail!("DuckDuckGo returned an unrecognized search results page");
    }
    Ok(json!({"source":"DuckDuckGo","results":results}).to_string())
}

fn result_url(base: &Url, href: &str) -> Option<Url> {
    let href = href.trim();
    let url = base.join(href).ok()?;
    let duckduckgo =
        matches!(url.host_str(), Some("duckduckgo.com" | "html.duckduckgo.com" | "www.duckduckgo.com"));
    let target = if duckduckgo && matches!(url.path(), "/l" | "/l/") {
        let (_, target) = url.query_pairs().find(|(key, _)| key == "uddg")?;
        Url::parse(&target).ok()?
    } else if (href.starts_with("//") || Url::parse(href).is_ok()) && !(duckduckgo && url.path() == "/y.js") {
        url
    } else {
        return None;
    };
    (matches!(target.scheme(), "http" | "https")
        && target.host_str().is_some()
        && target.username().is_empty()
        && target.password().is_none()
        && serde_json::to_string(target.as_str()).ok()?.len() <= 1300)
        .then_some(target)
}

fn walk(root: &Handle) -> impl Iterator<Item = Handle> {
    let mut stack = vec![root.clone()];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        if !matches!(&node.data, NodeData::Element { name, .. } if matches!(name.local.as_ref(), "script" | "style"))
        {
            stack.extend(node.children.borrow().iter().rev().cloned());
        }
        Some(node)
    })
}

fn attribute<T>(node: &Handle, name: &str, read: impl FnOnce(&str) -> T) -> Option<T> {
    let NodeData::Element { attrs, .. } = &node.data else { return None };
    let attrs = attrs.borrow();
    let attr = attrs.iter().find(|a| a.name.local.as_ref() == name)?;
    Some(read(&attr.value))
}

fn has_class(node: &Handle, class: &str) -> bool {
    attribute(node, "class", |value| value.split_ascii_whitespace().any(|c| c == class)).unwrap_or(false)
}

fn plain_text(node: &Handle, limit: usize) -> String {
    let mut text = String::new();
    for node in walk(node) {
        match &node.data {
            NodeData::Text { contents } => text.push_str(&contents.borrow()),
            NodeData::Element { name, .. } if name.local.as_ref() == "br" => text.push(' '),
            _ => {}
        }
    }
    let text: String = text.chars().filter(|c| !c.is_control() || c.is_whitespace()).collect();
    clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), limit)
}

#[cfg(test)]
mod tests;
