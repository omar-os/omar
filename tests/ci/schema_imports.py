#!/usr/bin/env python3
"""Exercise omarc's real filesystem import boundary without model calls."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
COMPILER = ROOT / "lang/.lake/build/bin/omarc"


class SchemaImports(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="omar-schema-imports-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.project = self.root / "project with spaces"
        self.project.mkdir()
        (self.project / "schemas").mkdir()
        self.schema = self.project / "schemas/decision.json"
        self.source = self.project / "review.omar"
        self.output = self.root / "compiled.json"
        self.schema.write_text(json.dumps({"type":"string", "enum":["continue","stop"]}))
        self.source.write_text('type Decision from "schemas/decision.json"\n'
            'team Review { input decision : Decision } main { review = Review() }')

    def compile(self):
        return subprocess.run([str(COMPILER), str(self.source), str(self.output)],
            cwd=self.root, capture_output=True, text=True, timeout=15)

    def test_relative_import_is_relative_to_source_not_cwd(self):
        result = self.compile()
        self.assertEqual(result.returncode, 0, result.stderr)
        ports = [item for item in json.loads(self.output.read_text())["instructions"]
            if item["op"] == "define_port"]
        self.assertEqual(ports[0]["type"], 'string in ["continue","stop"]')

    def test_absolute_import_path(self):
        self.source.write_text(f'type Decision from "{self.schema}" '
            'team T { input token : Decision } main { t = T() }')
        result = self.compile()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_missing_import_fails_with_name_and_path(self):
        self.schema.unlink()
        result = self.compile()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Decision", result.stderr)
        self.assertIn("decision.json", result.stderr)
        self.assertFalse(self.output.exists())

    def test_invalid_and_unsupported_schemas_fail(self):
        for schema in ["not json", "[]", '{"type":"string","enum":[]}',
            '{"type":"string","enum":[1]}', '{"type":"string","enum":["x","x"]}',
            '{"type":"string","enum":["x"],"format":"email"}',
            '{"type":"string","enum":["x"],"$ref":"remote.json"}']:
            with self.subTest(schema=schema):
                self.schema.write_text(schema)
                result = self.compile()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("schema type 'Decision'", result.stderr)
                self.assertFalse(self.output.exists())

    def test_rich_schema_and_wrappers_are_embedded(self):
        schema = {"type":"object", "required":["items"], "additionalProperties":False,
            "properties":{"items":{"type":"array", "items":{"type":"object",
                "required":["title","kind"], "properties":{"title":{"type":"string"},
                "kind":{"type":"string","enum":["paper","release"]}}}}}}
        self.schema.write_text(json.dumps(schema))
        self.source.write_text('type News from "schemas/decision.json" '
            'team T { input report : News output all : list<option<News>> } main { t = T() }')
        result = self.compile()
        self.assertEqual(result.returncode, 0, result.stderr)
        instructions = json.loads(self.output.read_text())["instructions"]
        definition = next(x for x in instructions if x["op"] == "define_type")
        self.assertEqual(json.loads(definition["type"].removeprefix("json schema ")), schema)
        self.assertTrue(any(x.get("type") == "list<option<"+definition["type"]+">>" for x in instructions))

    def test_primitives_and_non_string_enums(self):
        for schema in [{"type":kind} for kind in ["object","array","string","integer","number","boolean","null"]] + [
            {"type":"integer","enum":[1,2]}, {"type":"boolean","enum":[True,False]},
            {"type":"null","enum":[None]}, {"type":"object","enum":[{"x":1}]},
        ]:
            with self.subTest(schema=schema):
                self.schema.write_text(json.dumps(schema))
                result = self.compile()
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_pydantic_exports_are_preserved_without_python_dependency(self):
        fixtures = json.loads((ROOT / "tests/topology/src/schemas/pydantic.json").read_text())
        for case in fixtures["fixtures"]:
            with self.subTest(name=case["name"]):
                self.schema.write_text(json.dumps(case["schema"]))
                result = self.compile()
                self.assertEqual(result.returncode, 0, result.stderr)
                instructions = json.loads(self.output.read_text())["instructions"]
                definition = next(x for x in instructions if x["op"] == "define_type")
                self.assertEqual(json.loads(definition["type"].removeprefix("json schema ")), case["schema"])

    def test_references_stay_in_checked_local_definitions(self):
        for schema in [
            {"$ref":"file:///etc/passwd"}, {"$ref":"other.json#/$defs/T"},
            {"$defs":{},"$ref":"#/$defs/Missing"},
            {"$defs":{"T":{"type":"string"}},"$ref":"#/$defs/T/nope"},
            {"$defs":{"T":{"type":"string"}},"$ref":"#/$defs/%54"},
            {"$defs":{"T":{"type":"string"}},"$ref":"#/$defs/T~2"},
            {"$ref":"#/default","default":{"$ref":"https://example.com"}},
            {"$defs":{"Unused":{"format":"email","type":"string"}}},
            {"anyOf":[]}, {"anyOf":[42]}, {"$defs":[]},
        ]:
            with self.subTest(schema=schema):
                self.schema.write_text(json.dumps(schema))
                self.assertNotEqual(self.compile().returncode, 0)
        self.schema.write_text(json.dumps({"$defs":{"a/b~c":{"type":"string"}},"$ref":"#/$defs/a~1b~0c"}))
        self.assertEqual(self.compile().returncode, 0)

    def test_rich_schema_cannot_enter_native_rust_body(self):
        self.schema.write_text(json.dumps({"type":"object"}))
        self.source.write_text('type Report from "schemas/decision.json" '
            'team T { input report : Report output out : string '
            'reaction(report) -> out {= out = None; =} } main { t = T() }')
        result = self.compile()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot use port", result.stderr)
        # The name the program used, not the contract it expands to.
        self.assertIn("of type Report", result.stderr)
        self.assertNotIn("json schema {", result.stderr)

    def test_nested_unsupported_keywords_and_bad_fields_fail(self):
        for schema in [
            {"type":"object","properties":{"title":{"type":"string","format":"email"}}},
            {"type":"array","contains":{"type":"number"}}, {"type":"object","required":["x","x"]},
            {"type":"object","required":[1]}, {"type":"array","items":[]},
            {"type":"object","additionalProperties":42},
            {"type":"object","properties":{"x":{"$ref":"https://example.com/schema"}}},
            {"type":"object","$schema":"https://example.com/schema"},
        ]:
            with self.subTest(schema=schema):
                self.schema.write_text(json.dumps(schema))
                result = self.compile()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("schema type 'Decision'", result.stderr)

    def test_constraints_compile_and_remain_in_the_contract(self):
        schemas = [
            {"type":"array","minItems":1,"maxItems":5.0,"uniqueItems":True},
            {"type":"array","minItems":0.0,"maxItems":100},
            {"type":"string","minLength":1,"maxLength":80,"pattern":"^news"},
            {"type":"string","enum":["go","stop"],"minLength":3},
            {"type":"number","minimum":0,"maximum":1,"exclusiveMinimum":0,
                "exclusiveMaximum":1,"multipleOf":0.25},
            {"type":"object","minProperties":1,"maxProperties":3},
        ]
        for schema in schemas:
            with self.subTest(schema=schema):
                self.schema.write_text(json.dumps(schema))
                result = self.compile()
                self.assertEqual(result.returncode, 0, result.stderr)
                instructions = json.loads(self.output.read_text())["instructions"]
                definition = next(x for x in instructions if x["op"] == "define_type")
                self.assertEqual(json.loads(definition["type"].removeprefix("json schema ")), schema)

    def test_malformed_constraint_shapes_fail_compilation(self):
        for schema in [
            {"type":"array","minItems":-1}, {"type":"array","maxItems":1.5},
            {"type":"array","uniqueItems":"yes"}, {"type":"string","minLength":True},
            {"type":"string","pattern":1}, {"type":"number","minimum":"0"},
            {"type":"number","exclusiveMinimum":True}, {"type":"number","multipleOf":0},
            {"type":"object","maxProperties":-1}, {"type":"string","maxItems":5},
        ]:
            with self.subTest(schema=schema):
                self.schema.write_text(json.dumps(schema))
                result = self.compile()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("schema type 'Decision'", result.stderr)

    def test_extremely_small_fractional_count_is_rejected_without_expansion(self):
        self.schema.write_text('{"type":"array","maxItems":1e-1000000000}')
        result = self.compile()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nonnegative integer", result.stderr)

    def test_escaped_unicode_and_metadata_survive(self):
        values = ['a"b', "line\nend", "雪", ""]
        self.schema.write_text(json.dumps({"type":"string", "enum":values,
            "title":"Decision", "description":"Choose one", "$schema":
            "https://json-schema.org/draft/2020-12/schema"}))
        result = self.compile()
        self.assertEqual(result.returncode, 0, result.stderr)
        instructions = json.loads(self.output.read_text())["instructions"]
        port = next(item for item in instructions if item["op"] == "define_port")
        self.assertEqual(json.loads(port["type"].removeprefix("string in ")), values)
        declared = next(item for item in instructions if item["op"] == "define_type")
        self.assertEqual(declared["name"], "Decision")
        self.assertEqual(declared["type"], port["type"])
        self.assertEqual(declared["title"], "Decision")
        self.assertEqual(declared["description"], "Choose one")


if __name__ == "__main__":
    if not COMPILER.exists():
        raise SystemExit("Build omarc first: cd lang && lake build")
    unittest.main()
