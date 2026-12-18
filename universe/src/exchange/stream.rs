//! Stream the existing JSON arrays one record at a time. Unknown collection
//! fields remain intact when ownership and explicit member references change.
use super::*;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use std::{fmt, io::BufReader};

struct Versions<'a> {
    spool: &'a mut Spool,
    scope: &'a Scope,
    error: &'a mut Option<Error>,
}
impl<'de> DeserializeSeed<'de> for Versions<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> Visitor<'de> for Versions<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bundle versions")
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> std::result::Result<(), S::Error> {
        while let Some(version) = seq.next_element::<BundleVersion>()? {
            if let Err(error) = self.spool.push(&version, self.scope) {
                *self.error = Some(error);
                return Err(serde::de::Error::custom("invalid bundle version"));
            }
        }
        Ok(())
    }
}
struct Bundle<'a> {
    spool: &'a mut Spool,
    scope: &'a Scope,
    error: &'a mut Option<Error>,
}
impl<'de> Visitor<'de> for Bundle<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bundle manifest")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<(), M::Error> {
        let (mut format, mut version, mut origin, mut versions) = (None, None, None, false);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "format" if format.is_none() => format = Some(map.next_value::<String>()?),
                "format_version" if version.is_none() => version = Some(map.next_value::<u32>()?),
                "exported_by" if origin.is_none() => origin = Some(map.next_value::<String>()?),
                "versions" if !versions => {
                    map.next_value_seed(Versions {
                        spool: self.spool,
                        scope: self.scope,
                        error: self.error,
                    })?;
                    versions = true;
                }
                _ => {
                    return Err(serde::de::Error::custom(
                        "unknown or duplicate bundle field",
                    ))
                }
            }
        }
        if format.as_deref() != Some(FORMAT)
            || version != Some(1)
            || !versions
            || self.spool.len() == 0
            || origin.as_ref().is_none_or(|value| value.trim().is_empty())
        {
            return Err(serde::de::Error::custom(
                "unsupported bundle format or version count",
            ));
        }
        self.spool.exported_by = origin.unwrap();
        Ok(())
    }
}
pub(super) fn bundle(reader: impl Read, spool: &mut Spool, scope: &Scope) -> Result<()> {
    let mut failure = None;
    let mut decoder = serde_json::Deserializer::from_reader(BufReader::new(reader));
    let result = serde::Deserializer::deserialize_map(
        &mut decoder,
        Bundle {
            spool,
            scope,
            error: &mut failure,
        },
    );
    if let Some(error) = failure {
        return Err(error);
    }
    result?;
    decoder.end()?;
    Ok(())
}

struct Entries<'a, 'b> {
    visit: &'a mut dyn FnMut(&mut Value) -> Result<()>,
    output: &'a mut Option<&'b mut dyn Write>,
    error: &'a mut Option<Error>,
}
impl Entries<'_, '_> {
    fn emit(&mut self, value: &Value, comma: bool) -> Result<()> {
        if let Some(output) = self.output.as_mut() {
            if comma {
                output.write_all(b",")?;
            }
            serde_json::to_writer(&mut **output, value)?;
        }
        Ok(())
    }
}
impl<'de> DeserializeSeed<'de> for Entries<'_, '_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> std::result::Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> Visitor<'de> for Entries<'_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("collection entries")
    }
    fn visit_seq<S: SeqAccess<'de>>(mut self, mut seq: S) -> std::result::Result<(), S::Error> {
        let mut comma = false;
        while let Some(mut entry) = seq.next_element::<Value>()? {
            if let Err(error) = (self.visit)(&mut entry).and_then(|_| self.emit(&entry, comma)) {
                *self.error = Some(error);
                return Err(serde::de::Error::custom("invalid collection member"));
            }
            comma = true;
        }
        Ok(())
    }
}
struct Collection<'a, 'b> {
    visit: &'a mut dyn FnMut(&mut Value) -> Result<()>,
    output: Option<&'b mut dyn Write>,
    owner: &'a Scope,
    target: Option<&'a Scope>,
    error: &'a mut Option<Error>,
}
impl Collection<'_, '_> {
    fn write(
        &mut self,
        action: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> std::result::Result<(), String> {
        if let Some(output) = self.output.as_mut() {
            if let Err(error) = action(&mut **output) {
                *self.error = Some(error);
                return Err("collection output failed".into());
            }
        }
        Ok(())
    }
}
impl<'de> Visitor<'de> for Collection<'_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("material collection")
    }
    fn visit_map<M: MapAccess<'de>>(mut self, mut map: M) -> std::result::Result<(), M::Error> {
        let (mut version, mut kind, mut scope, mut entries, mut comma) =
            (None, None, None, false, false);
        self.write(|o| {
            o.write_all(b"{")?;
            Ok(())
        })
        .map_err(serde::de::Error::custom)?;
        while let Some(key) = map.next_key::<String>()? {
            self.write(|o| {
                if comma {
                    o.write_all(b",")?;
                }
                serde_json::to_writer(&mut *o, &key)?;
                o.write_all(b":")?;
                Ok(())
            })
            .map_err(serde::de::Error::custom)?;
            if key == "entries" {
                if entries {
                    return Err(serde::de::Error::custom("duplicate collection entries"));
                }
                entries = true;
                self.write(|o| {
                    o.write_all(b"[")?;
                    Ok(())
                })
                .map_err(serde::de::Error::custom)?;
                map.next_value_seed(Entries {
                    visit: self.visit,
                    output: &mut self.output,
                    error: self.error,
                })?;
                self.write(|o| {
                    o.write_all(b"]")?;
                    Ok(())
                })
                .map_err(serde::de::Error::custom)?;
            } else {
                let mut value: Value = map.next_value()?;
                match key.as_str() {
                    "schema_version" => version = value.as_u64(),
                    "kind" => kind = value.as_str().map(str::to_owned),
                    "scope" => {
                        scope = Some(
                            serde_json::from_value::<Scope>(value.clone())
                                .map_err(serde::de::Error::custom)?,
                        );
                        if let Some(target) = self.target {
                            value =
                                serde_json::to_value(target).map_err(serde::de::Error::custom)?;
                        }
                    }
                    _ => {}
                }
                self.write(|o| {
                    serde_json::to_writer(o, &value)?;
                    Ok(())
                })
                .map_err(serde::de::Error::custom)?;
            }
            comma = true;
        }
        if version != Some(1)
            || kind.as_deref() != Some("material_collection")
            || scope.as_ref() != Some(self.owner)
            || !entries
        {
            *self.error = Some(Error::Integrity(
                "material collection manifest differs from its recorded format or scope".into(),
            ));
            return Err(serde::de::Error::custom("invalid collection manifest"));
        }
        self.write(|o| {
            o.write_all(b"}")?;
            Ok(())
        })
        .map_err(serde::de::Error::custom)?;
        Ok(())
    }
}

pub(super) fn collection(
    reader: impl Read,
    owner: &Scope,
    target: Option<&Scope>,
    visit: &mut dyn FnMut(&mut Value) -> Result<()>,
    output: Option<&mut dyn Write>,
) -> Result<()> {
    let mut failure = None;
    let mut decoder = serde_json::Deserializer::from_reader(BufReader::new(reader));
    let result = serde::Deserializer::deserialize_map(
        &mut decoder,
        Collection {
            visit,
            output,
            owner,
            target,
            error: &mut failure,
        },
    );
    if let Some(error) = failure {
        return Err(error);
    }
    result?;
    decoder.end()?;
    Ok(())
}
