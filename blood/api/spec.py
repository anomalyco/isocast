#!/usr/bin/env python3
"""Assemble and verify the Blood engine's OpenRPC 1.3.2 specification.

Source of truth:
  blood/api/base.json        seeded from docs/openrpc.json (ASCII-escaped JSON)
  blood/api/areas/*.json     small per-area additions and corrections, applied
                             in sorted filename order

Usage:
  python3 blood/api/spec.py          # print merged OpenRPC 1.3.2 JSON
  python3 blood/api/spec.py --check  # validate overlays, $refs and engine parity
"""

from __future__ import annotations

import argparse
import copy
import json
import re
import sys
from pathlib import Path

SCHEMAS_PREFIX = "#/components/schemas/"
AREA_KEYS = frozenset({
    "info",
    "methods",
    "method_patches",
    "remove_methods",
    "schemas",
    "schema_patches",
})
METHOD_PATCH_KEYS = frozenset({
    "summary",
    "description",
    "result",
    "add_params",
    "remove_params",
    "x-isocast-params",
    "x-isocast-person-only",
    "x-isocast-stream",
})
SCHEMA_PATCH_KEYS = frozenset({
    "description",
    "add_properties",
    "update_properties",
    "remove_properties",
    "add_required",
    "remove_required",
    "add_one_of",
    "remove_one_of_kinds",
    "replace",
})


class SpecError(ValueError):
    """Raised when blood/api is invalid or drifts from the Blood engine."""


def release_payload(repo: Path, override: str | None = None) -> str:
    """Return the release payload ('rust' or 'blood') from scripts/release-payload.sh.

    Ignores ISOCAST_RELEASE_PAYLOAD so pre-cutover Blood packaging runs on a
    payload=rust checkout still check against the committed docs and index.
    Pass `override` (from an explicit --payload flag) for scratch runs.
    """
    if override is not None:
        if override not in ("rust", "blood"):
            raise SpecError(f"--payload: expected rust or blood, got {override!r}")
        return override
    switch = repo / "scripts/release-payload.sh"
    if not switch.is_file():
        raise SpecError(f"missing release payload switch: {switch}")
    text = switch.read_text(encoding="utf-8")
    matches = re.findall(r"^payload=([A-Za-z0-9_-]+)[ \t]*\r?$", text, flags=re.M)
    if len(matches) != 1 or matches[0] not in ("rust", "blood"):
        raise SpecError(f"{switch}: expected one payload=rust or payload=blood line")
    return matches[0]


def _check_keys(obj: object, allowed: frozenset[str], where: str) -> dict:
    if not isinstance(obj, dict):
        raise SpecError(f"{where}: expected a JSON object")
    unknown = sorted(set(obj) - allowed)
    if unknown:
        raise SpecError(f"{where}: unknown keys {unknown}; allowed: {sorted(allowed)}")
    return obj


def _variant_kind(variant: object) -> str | None:
    if not isinstance(variant, dict):
        return None
    props = variant.get("properties")
    if isinstance(props, dict):
        kind = props.get("kind")
        if isinstance(kind, dict) and isinstance(kind.get("const"), str):
            return kind["const"]
    return None


def _apply_schema_patch(schemas: dict, name: str, raw: object, where: str) -> None:
    patch = _check_keys(raw, SCHEMA_PATCH_KEYS, where)
    if name not in schemas:
        raise SpecError(f"{where}: unknown schema {name!r}")
    if "replace" in patch:
        if len(patch) != 1:
            raise SpecError(f"{where}: replace cannot be combined with other patch keys")
        schemas[name] = copy.deepcopy(patch["replace"])
        return
    target = schemas[name]
    if not isinstance(target, dict):
        raise SpecError(f"{where}: target schema {name!r} is not an object")
    if "description" in patch:
        target["description"] = patch["description"]
    if "add_properties" in patch:
        props = target.setdefault("properties", {})
        for prop, pschema in patch["add_properties"].items():
            if prop in props:
                raise SpecError(f"{where}.add_properties.{prop}: property already exists")
            props[prop] = copy.deepcopy(pschema)
        target["properties"] = dict(sorted(props.items()))
    if "update_properties" in patch:
        props = target.get("properties", {})
        for prop, pschema in patch["update_properties"].items():
            if prop not in props:
                raise SpecError(f"{where}.update_properties.{prop}: property does not exist")
            props[prop] = copy.deepcopy(pschema)
    if "remove_properties" in patch:
        props = target.get("properties", {})
        for prop in patch["remove_properties"]:
            if prop not in props:
                raise SpecError(f"{where}.remove_properties: {prop!r} does not exist")
            del props[prop]
        if "required" in target:
            target["required"] = [r for r in target["required"] if r not in patch["remove_properties"]]
    if "add_required" in patch:
        req = list(target.get("required", []))
        for prop in patch["add_required"]:
            if prop not in req:
                req.append(prop)
        target["required"] = req
    if "remove_required" in patch:
        req = list(target.get("required", []))
        for prop in patch["remove_required"]:
            if prop not in req:
                raise SpecError(f"{where}.remove_required: {prop!r} is not required")
            req.remove(prop)
        target["required"] = req
    if "remove_one_of_kinds" in patch:
        one_of = target.get("oneOf")
        if not isinstance(one_of, list):
            raise SpecError(f"{where}.remove_one_of_kinds: schema has no oneOf list")
        for kind in patch["remove_one_of_kinds"]:
            before = len(one_of)
            one_of = [v for v in one_of if _variant_kind(v) != kind]
            if len(one_of) == before:
                raise SpecError(f"{where}.remove_one_of_kinds: kind {kind!r} not found")
        target["oneOf"] = one_of
    if "add_one_of" in patch:
        one_of = target.get("oneOf")
        if not isinstance(one_of, list):
            raise SpecError(f"{where}.add_one_of: schema has no oneOf list")
        existing_kinds = {_variant_kind(v) for v in one_of} - {None}
        for variant in patch["add_one_of"]:
            vk = _variant_kind(variant)
            if vk is not None and vk in existing_kinds:
                raise SpecError(f"{where}.add_one_of: duplicate kind {vk!r}")
            if vk is not None:
                existing_kinds.add(vk)
            one_of.append(copy.deepcopy(variant))


def _apply_method_patch(method: dict, raw: object, where: str) -> None:
    patch = _check_keys(raw, METHOD_PATCH_KEYS, where)
    for key in ("summary", "description", "result", "x-isocast-params", "x-isocast-person-only", "x-isocast-stream"):
        if key in patch:
            method[key] = copy.deepcopy(patch[key])
    params = list(method.get("params", []))
    if "remove_params" in patch:
        names = {p["name"] for p in params}
        for pname in patch["remove_params"]:
            if pname not in names:
                raise SpecError(f"{where}.remove_params: {pname!r} does not exist")
        drop = set(patch["remove_params"])
        params = [p for p in params if p["name"] not in drop]
    if "add_params" in patch:
        names = {p["name"] for p in params}
        for entry in patch["add_params"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("name"), str) or "schema" not in entry:
                raise SpecError(f"{where}.add_params: each entry needs name and schema")
            if entry["name"] in names:
                raise SpecError(f"{where}.add_params: {entry['name']!r} already exists")
            names.add(entry["name"])
            params.append(copy.deepcopy(entry))
        params.sort(key=lambda p: p["name"])
    method["params"] = params


def _validate_method(entry: object, where: str) -> dict:
    if not isinstance(entry, dict):
        raise SpecError(f"{where}: expected a method object")
    name = entry.get("name")
    if not isinstance(name, str) or not name:
        raise SpecError(f"{where}: missing non-empty name")
    for field in ("summary", "description"):
        if not isinstance(entry.get(field), str) or not entry[field].strip():
            raise SpecError(f"{where} ({name}): missing non-empty {field}")
    if entry.get("paramStructure") != "by-name":
        raise SpecError(f"{where} ({name}): paramStructure must be 'by-name'")
    params = entry.get("params")
    if not isinstance(params, list):
        raise SpecError(f"{where} ({name}): params must be a list")
    seen: set[str] = set()
    for p in params:
        if not isinstance(p, dict) or not isinstance(p.get("name"), str) or "schema" not in p:
            raise SpecError(f"{where} ({name}): each param needs name and schema")
        if p["name"] in seen:
            raise SpecError(f"{where} ({name}): duplicate param {p['name']!r}")
        seen.add(p["name"])
    res = entry.get("result")
    if not isinstance(res, dict) or not isinstance(res.get("name"), str) or "schema" not in res:
        raise SpecError(f"{where} ({name}): result needs name and schema")
    return entry


def _check_refs(node: object, schemas: dict, where: str) -> None:
    if isinstance(node, dict):
        ref = node.get("$ref")
        if isinstance(ref, str):
            if not ref.startswith(SCHEMAS_PREFIX):
                raise SpecError(f"{where}: unsupported $ref {ref!r}")
            target = ref[len(SCHEMAS_PREFIX):]
            if target not in schemas:
                raise SpecError(f"{where}: dangling $ref {ref!r}")
        for k, v in node.items():
            _check_refs(v, schemas, f"{where}.{k}")
    elif isinstance(node, list):
        for i, v in enumerate(node):
            _check_refs(v, schemas, f"{where}[{i}]")


def load_openrpc(repo: Path) -> dict:
    """Load blood/api/base.json and apply blood/api/areas/*.json in sorted order."""
    api_dir = repo / "blood/api"
    base_path = api_dir / "base.json"
    if not base_path.is_file():
        raise SpecError(f"missing {base_path}")
    doc = json.loads(base_path.read_text(encoding="utf-8"))
    if doc.get("openrpc") != "1.3.2" or not isinstance(doc.get("methods"), list):
        raise SpecError(f"{base_path}: expected an OpenRPC 1.3.2 document")

    schemas = doc.setdefault("components", {}).setdefault("schemas", {})
    methods_by_name: dict[str, dict] = {}
    base_order: list[str] = []
    for m in doc["methods"]:
        name = m["name"]
        if name in methods_by_name:
            raise SpecError(f"{base_path}: duplicate method {name!r}")
        methods_by_name[name] = m
        base_order.append(name)

    added_names: list[str] = []
    areas_dir = api_dir / "areas"
    if areas_dir.is_dir():
        for path in sorted(areas_dir.glob("*.json"), key=lambda p: p.name):
            rel = f"blood/api/areas/{path.name}"
            area = _check_keys(json.loads(path.read_text(encoding="utf-8")), AREA_KEYS, rel)
            if "info" in area:
                if not isinstance(area["info"], dict):
                    raise SpecError(f"{rel}.info: expected an object")
                doc.setdefault("info", {}).update(copy.deepcopy(area["info"]))
            for sname, sdef in area.get("schemas", {}).items():
                if sname in schemas:
                    raise SpecError(f"{rel}.schemas.{sname}: schema already exists")
                schemas[sname] = copy.deepcopy(sdef)
            for sname, spatch in area.get("schema_patches", {}).items():
                _apply_schema_patch(schemas, sname, spatch, f"{rel}.schema_patches.{sname}")
            for mname in area.get("remove_methods", []):
                if mname not in methods_by_name:
                    raise SpecError(f"{rel}.remove_methods: unknown method {mname!r}")
                del methods_by_name[mname]
                if mname in base_order:
                    base_order.remove(mname)
                if mname in added_names:
                    added_names.remove(mname)
            for mname, mpatch in area.get("method_patches", {}).items():
                if mname not in methods_by_name:
                    raise SpecError(f"{rel}.method_patches.{mname}: unknown method")
                _apply_method_patch(methods_by_name[mname], mpatch, f"{rel}.method_patches.{mname}")
            for i, entry in enumerate(area.get("methods", [])):
                m = _validate_method(copy.deepcopy(entry), f"{rel}.methods[{i}]")
                mname = m["name"]
                if mname in methods_by_name:
                    raise SpecError(f"{rel}.methods[{i}]: duplicate method {mname!r}")
                m["params"] = sorted(m["params"], key=lambda p: p["name"])
                methods_by_name[mname] = m
                added_names.append(mname)

    doc["components"]["schemas"] = dict(sorted(schemas.items()))
    doc["methods"] = [methods_by_name[n] for n in base_order + sorted(added_names)]
    for m in doc["methods"]:
        _check_refs(m, doc["components"]["schemas"], f"methods.{m['name']}")
    for sname, sdef in doc["components"]["schemas"].items():
        _check_refs(sdef, doc["components"]["schemas"], f"components.schemas.{sname}")
    return doc


def _extract_fn_body(text: str, signature_re: str, where: str) -> str:
    m = re.search(signature_re, text)
    if not m:
        raise SpecError(f"{where}: could not find function matching {signature_re}")
    pos = m.end() - 1
    # Skip Blood `needs { ... }` and `fails { ... }` effect clauses before the body.
    while True:
        start = text.find("{", pos)
        if start < 0:
            raise SpecError(f"{where}: missing opening brace")
        prefix = text[:start].rstrip()
        if prefix.endswith("needs") or prefix.endswith("fails"):
            end = text.find("}", start + 1)
            if end < 0:
                raise SpecError(f"{where}: unbalanced effect clause")
            pos = end + 1
            continue
        break
    depth = 0
    in_str = False
    esc = False
    for i in range(start, len(text)):
        ch = text[i]
        if in_str:
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_str = False
        elif ch == '"':
            in_str = True
        elif ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return text[start + 1:i]
    raise SpecError(f"{where}: unbalanced braces")


def _split_methods(raw: str) -> list[str]:
    return [part.strip() for part in raw.split(",") if part.strip()]


def engine_methods(repo: Path) -> set[str]:
    """Return the exact set of JSON-RPC methods served by the Blood engine."""
    rpc_path = repo / "blood/pkg/isocast/proto/rpc.blood"
    rpc_text = rpc_path.read_text(encoding="utf-8")
    m = re.search(r'\bpub const METHODS:\s*str\s*=\s*"([^"]*)"', rpc_text)
    if not m:
        raise SpecError(f"{rpc_path}: missing pub const METHODS")
    proto_methods = _split_methods(m.group(1))
    parse_body = _extract_fn_body(rpc_text, r"\bpub fn parse_method\([^)]*\)[^{]*\{", str(rpc_path))
    parsed_arms = set(re.findall(r'"([a-z0-9_.]+)"\s*=>\s*\.Ok\(', parse_body))
    if set(proto_methods) != parsed_arms:
        diff_a = sorted(set(proto_methods) - parsed_arms)
        diff_b = sorted(parsed_arms - set(proto_methods))
        raise SpecError(f"{rpc_path}: METHODS and parse_method differ (only METHODS={diff_a}, only parse_method={diff_b})")

    core_dir = repo / "blood/apps/isocastd-core"
    consts: dict[str, list[str]] = {}
    for path in sorted(core_dir.glob("*.blood"), key=lambda p: p.name):
        text = path.read_text(encoding="utf-8")
        for cm in re.finditer(r'\bconst ([A-Z0-9_]+_METHODS):\s*str\s*=\s*"([^"]*)"', text):
            cname = cm.group(1)
            if cname in consts:
                raise SpecError(f"{path}: duplicate constant {cname}")
            consts[cname] = _split_methods(cm.group(2))

    plugins_path = core_dir / "plugins.blood"
    plugins_text = plugins_path.read_text(encoding="utf-8")
    methods_body = _extract_fn_body(plugins_text, r"\bpriv fn methods\(\)[^{]*\{", str(plugins_path))
    if "isocast.proto.METHODS" not in methods_body:
        raise SpecError(f"{plugins_path}: methods() no longer includes isocast.proto.METHODS")

    inline = re.findall(r'"([a-z][a-z0-9_.]*)"', methods_body)
    referenced = set(re.findall(r"\b([A-Z0-9_]+_METHODS)\b", methods_body))

    if "feature_methods()" in methods_body:
        feat_path = core_dir / "features.blood"
        feat_text = feat_path.read_text(encoding="utf-8")
        feat_body = _extract_fn_body(feat_text, r"\bpriv fn feature_methods\(\)[^{]*\{", str(feat_path))
        referenced.update(re.findall(r"\b([A-Z0-9_]+_METHODS)\b", feat_body))

    unknown_consts = sorted(referenced - set(consts))
    if unknown_consts:
        raise SpecError(f"{plugins_path}: referenced unknown method constants: {unknown_consts}")
    unreferenced = sorted(set(consts) - referenced)
    if unreferenced:
        raise SpecError(f"{core_dir}: *_METHODS constants not wired into methods(): {unreferenced}")

    all_names = list(proto_methods) + inline
    for cname in sorted(referenced):
        all_names.extend(consts[cname])

    seen: set[str] = set()
    dups: set[str] = set()
    for name in all_names:
        if name in seen:
            dups.add(name)
        seen.add(name)
    if dups:
        raise SpecError(f"{plugins_path}: duplicate methods in engine table: {sorted(dups)}")

    # Cross-check prefix-dispatched handlers so a newly added branch cannot
    # silently bypass plugins.blood:methods().
    proj_path = core_dir / "projector.blood"
    proj_body = _extract_fn_body(proj_path.read_text(encoding="utf-8"), r"\bpriv fn projectors\([^)]*\)[^{]*\{", str(proj_path))
    proj_handled = set(re.findall(r'method\s*==\s*"(projector_[a-z0-9_]+)"', proj_body))
    if proj_handled - seen:
        raise SpecError(f"{proj_path}: projector methods missing from methods(): {sorted(proj_handled - seen)}")

    plugin_body = _extract_fn_body(plugins_text, r"\bpriv fn plugin_rpc\([^)]*\)[^{]*\{", str(plugins_path))
    plugin_handled = set(re.findall(r'(?:name\s*==\s*"(plugin_[a-z0-9_]+)"|"(plugin_[a-z0-9_]+)"\s*=>)', plugin_body))
    plugin_names = {a or b for a, b in plugin_handled}
    if plugin_names - seen:
        raise SpecError(f"{plugins_path}: plugin methods missing from methods(): {sorted(plugin_names - seen)}")

    return seen


def check_engine_methods(repo: Path, doc: dict | None = None) -> set[str]:
    """Fail if the Blood engine serves a method blood/api lacks, or the reverse."""
    if doc is None:
        doc = load_openrpc(repo)
    served = engine_methods(repo)
    described = {m["name"] for m in doc["methods"]}
    missing = sorted(served - described)
    extra = sorted(described - served)
    problems = []
    if missing:
        problems.append("served by Blood engine, missing from blood/api: " + ", ".join(missing))
    if extra:
        problems.append("described in blood/api, not served by Blood engine: " + ", ".join(extra))
    if problems:
        raise SpecError("; ".join(problems))
    return served


def format_openrpc(doc: dict) -> str:
    """Deterministic OpenRPC JSON formatting matching docs/openrpc.json."""
    return json.dumps(doc, indent=2, ensure_ascii=False, sort_keys=True)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--check", action="store_true", help="validate blood/api and compare against the Blood engine")
    args = ap.parse_args()
    repo = Path(__file__).resolve().parents[2]
    try:
        doc = load_openrpc(repo)
        if args.check:
            served = check_engine_methods(repo, doc)
            schemas = len(doc.get("components", {}).get("schemas", {}))
            print(f"ok: {len(served)} methods match Blood engine, {schemas} schemas, all $refs valid")
            return 0
    except SpecError as exc:
        print(f"blood/api: {exc}", file=sys.stderr)
        return 1
    sys.stdout.buffer.write((format_openrpc(doc) + "\n").encode("utf-8"))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
