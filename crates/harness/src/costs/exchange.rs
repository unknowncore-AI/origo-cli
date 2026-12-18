//! Dated reference conversion, separate from provider tariffs and recorded costs.
use crate::{Harness, HarnessError, Result};
use aros_protocol::CurrencyExchangeRate;
use quick_xml::{events::Event, Reader};
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const SOURCE: &str = "https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml";
type Quote = Option<(Instant, Vec<CurrencyExchangeRate>)>;
static QUOTE: OnceLock<Mutex<Quote>> = OnceLock::new();

impl Harness {
    /// Called by the explicit model exchange-rate endpoint, never by a Run.
    pub async fn exchange_rates(&self) -> Result<Vec<CurrencyExchangeRate>> {
        let mut cached = QUOTE.get_or_init(|| Mutex::new(None)).lock().await;
        if let Some((at, rates)) = &*cached {
            if at.elapsed() < Duration::from_secs(3600) {
                return Ok(rates.clone());
            }
        }
        let response = reqwest::Client::new()
            .get(SOURCE)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| {
                HarnessError::Execution(format!("Exchange-rate source unavailable: {e}"))
            })?;
        let text = response.text().await.map_err(|e| {
            HarnessError::Execution(format!("Exchange-rate source unreadable: {e}"))
        })?;
        let rates = parse(&text).ok_or_else(|| {
            HarnessError::Execution("ECB response has no complete dated USD/CNY quotation".into())
        })?;
        *cached = Some((Instant::now(), rates.clone()));
        Ok(rates)
    }
}

fn parse(xml: &str) -> Option<Vec<CurrencyExchangeRate>> {
    let mut reader = Reader::from_str(xml);
    let mut date = None;
    let mut usd = None;
    let mut cny = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(item) | Event::Empty(item) => {
                let mut currency = None;
                let mut rate = None;
                for attribute in item.attributes() {
                    let attribute = attribute.ok()?;
                    let value = attribute
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .ok()?;
                    match attribute.key.as_ref() {
                        "time" => {
                            chrono::NaiveDate::parse_from_str(&value, "%Y-%m-%d").ok()?;
                            date = Some(value.into_owned());
                        }
                        "currency" => currency = Some(value.into_owned()),
                        "rate" => {
                            rate = value
                                .parse::<f64>()
                                .ok()
                                .filter(|r| r.is_finite() && *r > 0.0)
                        }
                        _ => (),
                    }
                }
                match currency.as_deref() {
                    Some("USD") => usd = rate,
                    Some("CNY") => cny = rate,
                    _ => (),
                }
            }
            Event::Eof => break,
            _ => (),
        }
    }
    let rate = cny? / usd?;
    rate.is_finite().then_some(vec![CurrencyExchangeRate {
        base_currency: "USD".into(),
        quote_currency: "CNY".into(),
        rate,
        as_of: date?,
        source: SOURCE.into(),
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ecb_cross_rate_preserves_quote_date_and_rejects_missing_currency() {
        let xml="<gesmes:Envelope><Cube><Cube time='2026-11-03'><Cube currency='USD' rate='1.1179'/><Cube currency='CNY' rate='7.4590'/></Cube></Cube></gesmes:Envelope>";
        let rates = parse(xml).unwrap();
        assert_eq!(rates[0].as_of, "2026-11-03");
        assert!((rates[0].rate - 7.4590 / 1.1179).abs() < 1e-12);
        assert!(parse(&xml.replace("CNY", "JPY")).is_none());
        assert!(parse(&xml.replace("1.1179", "0")).is_none());
    }
}
