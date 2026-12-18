//! Stateless CSL formatting. Research supplies exact, already-selected versions.
use crate::{Error, Result};
use hayagriva::{
    archive::{locales, ArchivedStyle},
    citationberg::{
        json::Item,
        taxonomy::{Locator, Variable},
        LocaleCode, Style, StyleClass,
    },
    BibliographyDriver, BibliographyRequest, BufWriteFormat, CitationItem, CitationRequest,
    LocatorPayload, SpecificLocator,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, str::FromStr};

const STYLES: &[&str] = &[
    "apa",
    "ieee",
    "vancouver",
    "chicago-author-date",
    "gb-7714-2015-numeric",
    "gb-7714-2015-author-date",
    "chicago-notes",
    "chicago-shortened-notes",
    "gb-7714-2015-note",
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderRequest {
    style: String,
    locale: String,
    items: Vec<Value>,
    citations: Vec<Vec<CiteItem>>,
    #[serde(default)]
    note_numbers: Option<Vec<u32>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CiteItem {
    id: String,
    #[serde(default)]
    locator: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

pub fn styles() -> Value {
    let items: Vec<_> = STYLES
        .iter()
        .map(|id| json!({"id": id, "title": ArchivedStyle::by_name(id).unwrap().display_name()}))
        .collect();
    json!({"items": items, "default_style": "apa", "default_locale": "en-US"})
}

pub fn render(request: RenderRequest) -> Result<Value> {
    if !STYLES.contains(&request.style.as_str()) {
        return Err(Error::Invalid(
            "Choose a citation style from the installed style catalog".into(),
        ));
    }
    let Style::Independent(style) = ArchivedStyle::by_name(&request.style).unwrap().get() else {
        return Err(Error::Invalid(
            "Citation style requires an unavailable parent style".into(),
        ));
    };
    let locales = locales();
    let notes = style.settings.class == StyleClass::Note;
    if let Some(numbers) = &request.note_numbers {
        if numbers.len() != request.citations.len()
            || numbers.contains(&0)
            || numbers.windows(2).any(|pair| pair[0] > pair[1])
        {
            return Err(Error::Invalid(
                "Citation note numbers must follow document order, one positive number per cluster"
                    .into(),
            ));
        }
    }
    let locale = LocaleCode(request.locale.clone());
    if !locales
        .iter()
        .any(|entry| entry.lang.as_ref() == Some(&locale))
    {
        return Err(Error::Invalid(format!(
            "Citation locale {} is not installed",
            request.locale
        )));
    }
    let entries = request
        .items
        .into_iter()
        .map(item)
        .collect::<Result<Vec<_>>>()?;
    let mut index = HashMap::new();
    for entry in &entries {
        let id = entry
            .id()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Error::Invalid("Citation item needs an id".into()))?;
        if index.insert(id.into_owned(), entry).is_some() {
            return Err(Error::Invalid("Citation item ids must be unique".into()));
        }
    }
    let mut driver = BibliographyDriver::new();
    for (position, cluster) in request.citations.iter().enumerate() {
        if cluster.is_empty() {
            return Err(Error::Invalid("Citation cluster cannot be empty".into()));
        }
        let mut items = Vec::with_capacity(cluster.len());
        for cite in cluster {
            let entry = index.get(&cite.id).ok_or_else(|| {
                Error::Invalid(format!("Citation item {} was not supplied", cite.id))
            })?;
            let locator = cite
                .locator
                .as_deref()
                .map(|value| {
                    let label = cite.label.as_deref().unwrap_or("page");
                    Locator::from_str(label)
                        .map(|label| SpecificLocator(label, LocatorPayload::Str(value)))
                        .map_err(|_| {
                            Error::Invalid(format!("Unsupported citation locator {label}"))
                        })
                })
                .transpose()?;
            items.push(CitationItem::with_locator(*entry, locator));
        }
        driver.citation(CitationRequest::new(
            items,
            &style,
            Some(locale.clone()),
            &locales,
            notes.then(|| {
                request
                    .note_numbers
                    .as_ref()
                    .map_or(position + 1, |numbers| numbers[position] as usize)
            }),
        ));
    }
    let result = driver.finish(BibliographyRequest::new(&style, Some(locale), &locales));
    let mut citations = Vec::with_capacity(result.citations.len());
    for cite in result.citations {
        let mut text = String::new();
        cite.citation
            .write_buf(&mut text, BufWriteFormat::Plain)
            .unwrap();
        citations.push(text);
    }
    let mut bibliography = Vec::new();
    if let Some(rendered) = result.bibliography {
        for entry in rendered.items {
            let mut text = String::new();
            if let Some(first) = entry.first_field {
                first.write_buf(&mut text, BufWriteFormat::Plain).unwrap();
                if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                    text.push(' ');
                }
            }
            entry
                .content
                .write_buf(&mut text, BufWriteFormat::Plain)
                .unwrap();
            bibliography.push(json!({"id": entry.key, "text": text}));
        }
    }
    Ok(json!({"style": request.style, "locale": request.locale,
              "citation_format": if notes { "note" } else { "in-text" },
              "citations": citations, "bibliography": bibliography}))
}

fn item(value: Value) -> Result<Item> {
    let mut fields = value
        .as_object()
        .cloned()
        .ok_or_else(|| Error::Invalid("Citation item must be a CSL-JSON object".into()))?;
    fields.retain(|name, value| {
        !value.is_null()
            && (name == "id"
                || name == "type"
                || serde_json::from_value::<Variable>(json!(name)).is_ok())
    });
    serde_json::from_value(Value::Object(fields))
        .map_err(|error| Error::Invalid(format!("Invalid CSL-JSON item: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_styles_render_locators_and_preserve_authored_note_distance() {
        let request = json!({"style":"chicago-notes", "locale":"en-US", "items":[
            {"id":"A", "type":"book", "title":"Spectral Conditions",
             "author":[{"family":"Doe","given":"Jane"}], "issued":{"date-parts":[[2025]]},
             "publisher":"Research Press"}
        ], "citations":[[{"id":"A","locator":"12","label":"page"}],
                        [{"id":"A","locator":"19","label":"page"}]],
           "note_numbers":[2,8]});
        for name in [
            "chicago-notes",
            "chicago-shortened-notes",
            "gb-7714-2015-note",
        ] {
            let mut selected = request.clone();
            selected["style"] = json!(name);
            let result = render(serde_json::from_value(selected).unwrap()).unwrap();
            assert_eq!(result["citation_format"], "note");
            assert_eq!(result["citations"].as_array().unwrap().len(), 2);
            assert!(
                result["citations"][0].as_str().unwrap().contains("12"),
                "{result}"
            );
            assert!(
                result["citations"][1].as_str().unwrap().contains("19"),
                "{result}"
            );
            assert_eq!(result["bibliography"][0]["id"], "A");
        }
        // Pure authored notes may intervene, and several citation clusters may
        // share one authored note. CSL measures note distance, not cluster count.
        let style = hayagriva::citationberg::IndependentStyle::from_xml(
            r#"
            <style xmlns="http://purl.org/net/xbiblio/csl" version="1.0" class="note">
              <info><title>Note positions</title><id>urn:aros:test:note-positions</id></info>
              <citation near-note-distance="2"><layout>
                <choose><if position="near-note"><text value="near:"/></if>
                  <else><text value="far:"/></else></choose>
                <text variable="first-reference-note-number"/>
              </layout></citation>
            </style>"#,
        )
        .unwrap();
        let locales = locales();
        let entries: Vec<_> = ["A", "B", "C", "D"]
            .into_iter()
            .map(|id| item(json!({"id": id, "type":"book", "title":id})).unwrap())
            .collect();
        let mut driver = BibliographyDriver::new();
        for (entry, number) in [(0, 1), (0, 8), (1, 8), (2, 8), (3, 8), (0, 10)] {
            driver.citation(CitationRequest::new(
                vec![CitationItem::with_entry(&entries[entry])],
                &style,
                Some(LocaleCode("en-US".into())),
                &locales,
                Some(number),
            ));
        }
        let result = driver.finish(BibliographyRequest::new(
            &style,
            Some(LocaleCode("en-US".into())),
            &locales,
        ));
        let rendered: Vec<_> = result
            .citations
            .into_iter()
            .map(|cite| {
                let mut text = String::new();
                cite.citation
                    .write_buf(&mut text, BufWriteFormat::Plain)
                    .unwrap();
                text
            })
            .collect();
        assert_eq!(
            rendered,
            ["far:1", "far:1", "far:8", "far:8", "far:8", "near:1"]
        );
    }

    #[test]
    fn document_driver_disambiguates_and_reuses_numeric_positions() {
        let mut request = json!({"style":"apa","locale":"en-US", "items":[
            {"id":"A","type":"article-journal","title":"Alpha result",
             "author":[{"family":"Doe","given":"Jane"}],"issued":{"date-parts":[[2025]]},
             "custom":{"import":"retained only in source"}},
            {"id":"B","type":"article-journal","title":"Beta result",
             "author":[{"family":"Doe","given":"Jane"}],"issued":{"date-parts":[[2025]]}}
        ], "citations":[[{"id":"B"}],[{"id":"A","locator":"12","label":"page"}],[{"id":"B"}]]});
        let apa = render(serde_json::from_value(request.clone()).unwrap()).unwrap();
        assert!(
            apa["citations"][0].as_str().unwrap().contains("2025b"),
            "{apa}"
        );
        assert!(apa["citations"][1]
            .as_str()
            .unwrap()
            .contains("2025a, p. 12"));
        assert_eq!(apa["citations"][0], apa["citations"][2]);
        assert_eq!(apa["bibliography"][0]["id"], "A");
        request["style"] = json!("ieee");
        let ieee = render(serde_json::from_value(request).unwrap()).unwrap();
        assert_eq!(ieee["citations"][0], "[1]");
        assert_eq!(ieee["citations"][2], "[1]");
        assert_eq!(ieee["bibliography"][0]["id"], "B");
        assert!(ieee["bibliography"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[1] "));

        let mut items = Vec::new();
        let mut citations = Vec::new();
        for family in ["Alpha", "Beta", "Gamma", "Delta", "Epsilon"] {
            for title in ["Second", "First"] {
                let id = format!("{family}-{title}");
                items.push(json!({"id":id,"type":"article-journal","title":title,
                    "author":[{"family":family}],"issued":{"date-parts":[[2025]]}}));
                citations.push(json!([{"id":id}]));
            }
        }
        let multiple = render(
            serde_json::from_value(json!({"style":"apa","locale":"en-US",
            "items":items,"citations":citations}))
            .unwrap(),
        )
        .unwrap();
        for (index, cite) in multiple["citations"].as_array().unwrap().iter().enumerate() {
            let suffix = if index % 2 == 0 { "2025b" } else { "2025a" };
            assert!(cite.as_str().unwrap().contains(suffix), "{multiple}");
        }
    }
}
