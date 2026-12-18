#!/usr/bin/env python3
"""Generate all protocol bindings from the supported JSON Schema vocabulary.

Uses only the Python standard library. Unrecognized shapes fail generation so
that a new schema feature cannot silently change one language's wire contract.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "contracts/schema.json"


def pascal(value: str) -> str:
    return "".join(word[:1].upper() + word[1:] for word in re.split(r"[^A-Za-z0-9]+", value))


def snake(value: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "_", value).lower()


def rust_field(value: str) -> str:
    # Wire names such as source-page "ref" are valid JSON keys and Rust keywords.
    return "r#" + value if value in {"ref", "type", "match", "loop", "move", "mod", "use", "fn", "struct", "enum", "impl", "trait", "where", "in", "for", "if", "else", "return", "break", "continue", "const", "static", "let", "mut", "pub", "async", "await", "dyn"} else value


def ref_name(schema: dict) -> str:
    prefix = "#/$defs/"
    ref = schema["$ref"]
    if not ref.startswith(prefix) or "/" in ref[len(prefix) :]:
        raise ValueError(f"Only local named references are supported: {ref}")
    return ref[len(prefix) :]


def nullable_inner(schema: dict) -> dict | None:
    variants = schema.get("anyOf")
    if variants is None:
        return None
    if len(variants) != 2 or variants[1] != {"type": "null"}:
        raise ValueError(f"Only value-or-null anyOf fields are supported: {schema}")
    return variants[0]


def union_tag(schema: dict) -> str:
    variants = schema["oneOf"]
    candidates = [field for field, value in variants[0]["properties"].items() if "const" in value]
    candidates = [field for field in candidates if all("const" in variant["properties"].get(field, {}) for variant in variants)]
    if len(candidates) != 1:
        raise ValueError("Tagged unions require one common constant discriminator")
    return candidates[0]


def field_type(schema: dict, language: str) -> str:
    inner = nullable_inner(schema)
    if inner is not None:
        value = field_type(inner, language)
        return {"rust": f"Option<{value}>", "typescript": f"{value} | null", "python": f"{value} | None"}[language]
    if "$ref" in schema:
        name = ref_name(schema)
        return f"Box<{name}>" if language == "rust" and schema.get("x-rust-box") else name
    if "const" in schema and language != "rust":
        value = json.dumps(schema["const"], ensure_ascii=False)
        return f"Literal[{value}]" if language == "python" else value
    kind = schema.get("type")
    if kind is None:
        if schema:
            raise ValueError(f"Unsupported anonymous schema: {schema}")
        return {"rust": "serde_json::Value", "typescript": "JsonValue", "python": "Any"}[language]
    primitives = {
        "string": {"rust": "String", "typescript": "string", "python": "str"},
        "boolean": {"rust": "bool", "typescript": "boolean", "python": "bool"},
        "number": {"rust": "f64", "typescript": "number", "python": "float"},
    }
    if kind in primitives:
        return primitives[kind][language]
    if kind == "integer":
        if language != "rust":
            return "number" if language == "typescript" else "int"
        formats = {"uint8": "u8", "uint16": "u16", "uint32": "u32", "int32": "i32"}
        return formats.get(schema.get("format"), "u64" if schema.get("minimum", -1) >= 0 else "i64")
    if kind == "array":
        item = field_type(schema["items"], language)
        return {"rust": f"Vec<{item}>", "typescript": f"Array<{item}>", "python": f"list[{item}]"}[language]
    if kind == "object" and "properties" not in schema:
        value = field_type(schema["additionalProperties"], language)
        return {
            "rust": f"std::collections::BTreeMap<String, {value}>",
            "typescript": f"Record<string, {value}>",
            "python": f"dict[str, {value}]",
        }[language]
    raise ValueError(f"Unsupported field schema: {schema}")


def optional(schema: dict, field: str) -> bool:
    return field not in schema.get("required", []) and "default" not in schema["properties"][field]


def default_expr(schema: dict) -> str:
    if "default" not in schema:
        return "Default::default()"
    value = schema["default"]
    if isinstance(value, str):
        if "$ref" in schema:
            return f"{ref_name(schema)}::{pascal(value)}"
        return json.dumps(value, ensure_ascii=False) + ".to_owned()"
    if value is True:
        return "true"
    if value is False:
        return "false"
    if isinstance(value, (int, float)):
        return str(value)
    if value == [] or value == {}:
        return "Default::default()"
    raise ValueError(f"Unsupported default: {value!r}")


def rust_fields(name: str, schema: dict, indent: str, public: bool = True, tag: str | None = None) -> list[str]:
    result = []
    for field, definition in schema["properties"].items():
        if field == tag:
            continue
        kind = field_type(definition, "rust")
        if optional(schema, field):
            if nullable_inner(definition) is not None:
                if definition.get("x-rust-preserve-absence"):
                    kind = f"Option<{kind}>"
                    result.append(indent + '#[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present_nullable")]')
                else:
                    result.append(indent + '#[serde(default)]')
            else:
                kind = f"Option<{kind}>"
                result.append(indent + '#[serde(default, skip_serializing_if = "Option::is_none")]')
        elif "default" in definition:
            function = f"{snake(name)}_{field}_default"
            result.append(indent + f'#[serde(default = "{function}")]')
        elif nullable_inner(definition) is not None:
            result.append(indent + '#[serde(deserialize_with = "required_nullable")]')
        for alias in definition.get("x-legacy-aliases", []):
            result.append(indent + f'#[serde(alias = {json.dumps(alias)})]')
        visibility = "pub " if public else ""
        result.append(f"{indent}{visibility}{rust_field(field)}: {kind},")
    return result


def rust_default_helpers(name: str, schema: dict) -> list[str]:
    result = []
    for field, definition in schema["properties"].items():
        if "default" in definition:
            result += [
                f"fn {snake(name)}_{field}_default() -> {field_type(definition, 'rust')} {{",
                f"    {default_expr(definition)}",
                "}",
                "",
            ]
    return result


def rust_constructor(schema: dict, indent: str, tag: str | None = None) -> list[str]:
    return [
        f"{indent}{rust_field(field)}: {default_expr(definition)},"
        for field, definition in schema["properties"].items()
        if field != tag
    ]


def rust_bindings(definitions: dict) -> str:
    lines = [
        "// Generated by tools/generate_contracts.py; edit contracts/schema.json.",
        "use serde::{Deserialize, Serialize};",
        "",
        "// A required nullable field distinguishes explicit null from an omitted command.",
        "fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>",
        "where D: serde::Deserializer<'de>, T: Deserialize<'de> {",
        "    Option::<T>::deserialize(deserializer)",
        "}",
        "",
        "// Selected optional nullable projections retain omitted, null and present values.",
        "fn present_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>",
        "where D: serde::Deserializer<'de>, T: Deserialize<'de> {",
        "    Option::<T>::deserialize(deserializer).map(Some)",
        "}",
        "",
    ]
    derives = "#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]"
    for name, schema in definitions.items():
        if "enum" in schema:
            lines += [
                "#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]",
                '#[serde(rename_all = "snake_case")]',
                f"pub enum {name} {{",
            ]
            for value in schema["enum"]:
                if not re.fullmatch(r"[a-z][a-z0-9_]*", value):
                    lines += [f"    #[serde(rename = {json.dumps(value)})]"]
                for alias in schema.get("x-legacy-aliases", {}).get(value, []):
                    lines += [f"    #[serde(alias = {json.dumps(alias)})]"]
                lines += [f"    {pascal(value)},"]
            lines += ["}", "", f"impl Default for {name} {{", "    fn default() -> Self {", f"        Self::{pascal(schema['enum'][0])}", "    }", "}", ""]
            lines += [f"impl {name} {{", "    pub const fn as_str(self) -> &'static str {", "        match self {"]
            lines += [f'            Self::{pascal(value)} => "{value}",' for value in schema["enum"]]
            lines += ["        }", "    }", "}", ""]
        elif "oneOf" in schema:
            discriminator = union_tag(schema)
            lines += [derives, f'#[serde(tag = "{discriminator}", rename_all = "snake_case", deny_unknown_fields)]', f"pub enum {name} {{"]
            for variant in schema["oneOf"]:
                tag = variant["properties"][discriminator]["const"]
                lines += [f"    {pascal(tag)} {{"]
                lines += rust_fields(name + pascal(tag), variant, "        ", public=False, tag=discriminator)
                lines += ["    },"]
            lines += ["}", "", f"impl Default for {name} {{", "    fn default() -> Self {"]
            first = schema["oneOf"][0]
            lines += [f"        Self::{pascal(first['properties'][discriminator]['const'])} {{"]
            lines += rust_constructor(first, "            ", tag=discriminator)
            lines += ["        }", "    }", "}", ""]
            for variant in schema["oneOf"]:
                lines += rust_default_helpers(name + pascal(variant["properties"][discriminator]["const"]), variant)
        elif schema.get("type") == "object":
            lines += [derives]
            if schema.get("additionalProperties") is False:
                lines += ["#[serde(deny_unknown_fields)]"]
            lines += [f"pub struct {name} {{"]
            lines += rust_fields(name, schema, "    ")
            lines += ["}", "", f"impl Default for {name} {{", "    fn default() -> Self {", "        Self {"]
            lines += rust_constructor(schema, "            ")
            lines += ["        }", "    }", "}", ""]
            lines += rust_default_helpers(name, schema)
        else:
            raise ValueError(f"Unsupported definition: {name}")
    return "\n".join(lines)


def typed_object(name: str, schema: dict, language: str) -> list[str]:
    is_ts = language == "typescript"
    result = [f"export interface {name} {{" if is_ts else f"class {name}(TypedDict):"]
    for field, definition in schema["properties"].items():
        kind = field_type(definition, language)
        is_optional = field not in schema.get("required", [])
        if is_ts:
            result.append(f"  {field}{'?' if is_optional else ''}: {kind};")
        else:
            result.append(f"    {field}: {'NotRequired[' + kind + ']' if is_optional else kind}")
    if not schema["properties"] and not is_ts:
        result.append("    pass")
    result += ["}", ""] if is_ts else [""]
    return result


def script_bindings(definitions: dict, language: str) -> str:
    is_ts = language == "typescript"
    marker = "//" if is_ts else "#"
    lines = [f"{marker} Generated by tools/generate_contracts.py; edit contracts/schema.json."]
    if is_ts:
        lines += [
            "export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };",
            "export const SCHEMA_VERSION = 1 as const;",
            "",
        ]
    else:
        lines += ["from __future__ import annotations", "", "from typing import Any, Literal, NotRequired, TypedDict", "", "SCHEMA_VERSION = 1", ""]
    for name, schema in definitions.items():
        if "enum" in schema:
            values = [json.dumps(item) for item in schema["enum"]]
            lines += [f"export type {name} = {' | '.join(values)};" if is_ts else f"{name} = Literal[{', '.join(values)}]", ""]
        elif "oneOf" in schema:
            discriminator = union_tag(schema)
            variants = []
            for variant in schema["oneOf"]:
                variant_name = name + pascal(variant["properties"][discriminator]["const"])
                variants.append(variant_name)
                lines += typed_object(variant_name, variant, language)
            lines += [f"export type {name} = {' | '.join(variants)};" if is_ts else f"{name} = {' | '.join(variants)}", ""]
        else:
            lines += typed_object(name, schema, language)
    return "\n".join(lines)


if __name__ == "__main__":
    types = json.loads(SOURCE.read_text())["$defs"]
    (ROOT / "crates/protocol/src/generated.rs").write_text(rust_bindings(types))
    (ROOT / "contracts/generated/python/aros_protocol.py").write_text(script_bindings(types, "python"))
