"""Regression tests for non-waivable dependency direction rules."""
import sys
import unittest

sys.dont_write_bytecode = True

from check_boundaries import _sse_inserted_types, _sse_optional_copy_fields, compare_layers, module_edges, strip_rust


class LayerTests(unittest.TestCase):
    def test_catalog_and_adapters_follow_allowed_direction(self):
        edges = [
            ["server", "model_catalog"], ["ui", "model_catalog"],
            ["model_catalog", "connections"], ["model_catalog", "present"],
            ["model_catalog", "session"],
        ]
        self.assertEqual(compare_layers({"edges": edges}), [])

    def test_server_cannot_reintroduce_terminal_ui_dependency(self):
        self.assertEqual(len(compare_layers({"edges": [["server", "ui"]]})), 1)

    def test_catalog_cannot_depend_on_entry_points_or_unapproved_modules(self):
        for target in ["ui", "server", "cli", "control", "workbench", "new_module"]:
            with self.subTest(target=target):
                self.assertEqual(len(compare_layers({"edges": [["model_catalog", target]]})), 1)

    def test_workbench_extracted_boundaries_cannot_regress(self):
        for edge in [
            ["control", "workbench"],
            ["gitflow", "workbench"],
            ["workbench", "server"],
        ]:
            with self.subTest(edge=edge):
                self.assertEqual(len(compare_layers({"edges": [edge]})), 1)
        for edge in [
            ["control", "repo_ops"],
            ["gitflow", "repo_ops"],
            ["repo_ops", "osutil"],
            ["workbench", "repo_ops"],
            ["workbench_host", "control"],
        ]:
            with self.subTest(edge=edge):
                self.assertEqual(compare_layers({"edges": [edge]}), [])

    def test_state_rules_stay_independent_of_adapters(self):
        self.assertEqual(compare_layers({"edges": [["workbench_state", "workbench_state_rules"]]}), [])
        for target in ["workbench_state", "server", "workbench", "auth", "session"]:
            with self.subTest(target=target):
                self.assertEqual(len(compare_layers({"edges": [["workbench_state_rules", target]]})), 1)

    def test_state_rule_super_references_are_detected(self):
        modules = {"workbench_state_rules", "auth", "server"}
        for source, expected in [
            ("use super::auth;", {"auth"}),
            ("fn f() { super::auth::home(); }", {"auth"}),
            ("use super::{auth, server::Hub};", {"auth", "server"}),
            ("use crate::{auth, server::Hub};", {"auth", "server"}),
            ("use super::*;", {"wildcard_root_import"}),
            ("use crate::*;", {"wildcard_root_import"}),
            ("use super::{auth, *};", {"auth", "wildcard_root_import"}),
        ]:
            with self.subTest(source=source):
                edges = module_edges("workbench_state_rules", strip_rust(source), modules)
                self.assertEqual(edges, expected)
                expected_failures = len(expected) + ("wildcard_root_import" in expected)
                self.assertEqual(
                    len(compare_layers({"edges": [["workbench_state_rules", target] for target in edges]})),
                    expected_failures,
                )

    def test_guarded_modules_detect_super_imports_and_enforce_boundaries(self):
        modules = {
            "model_catalog",
            "repo_ops",
            "workbench_host",
            "server",
            "connections",
            "workbench",
            "ui",
        }
        cases = [
            ("model_catalog", "server"),
            ("repo_ops", "server"),
            ("workbench_host", "server"),
            ("server", "ui"),
            ("connections", "workbench"),
            ("workbench", "server"),
        ]
        for source, target in cases:
            with self.subTest(source=source, target=target):
                edges = module_edges(source, strip_rust(f"use super::{target};"), modules)
                self.assertEqual(edges, {target})
                self.assertEqual(
                    len(compare_layers({"edges": [[source, target]]})), 1
                )

        edges = module_edges(
            "server", strip_rust("use super::{ui, *};"), modules
        )
        self.assertEqual(edges, {"ui", "wildcard_root_import"})
        self.assertEqual(
            len(compare_layers({"edges": [["server", target] for target in edges]})),
            2,
        )
        for source in [
            "model_catalog",
            "repo_ops",
            "workbench_host",
            "connections",
            "workbench",
        ]:
            with self.subTest(source=source):
                expected_failures = 1 + (source == "model_catalog")
                self.assertEqual(
                    len(compare_layers({"edges": [[source, "wildcard_root_import"]]})),
                    expected_failures,
                )

    def test_config_rules_break_connections_workbench_cycle(self):
        self.assertEqual(
            len(compare_layers({"edges": [["connections", "workbench"]]})), 1
        )
        allowed = [
            ["connections", "config_rules"],
            ["connections", "repo_ops"],
            ["workbench", "config_rules"],
            ["config_rules", "repo_ops"],
        ]
        self.assertEqual(compare_layers({"edges": allowed}), [])
        for target in ["workbench", "connections", "server", "ui", "cli", "control", "session", "compaction", "judge", "memory", "providers", "new_module"]:
            with self.subTest(target=target):
                self.assertEqual(
                    len(compare_layers({"edges": [["config_rules", target]]})), 1
                )
        modules = {"config_rules", "workbench", "server"}
        edges = module_edges("config_rules", strip_rust("use super::{workbench, *};"), modules)
        self.assertEqual(edges, {"workbench", "wildcard_root_import"})
        self.assertEqual(
            len(compare_layers({"edges": [["config_rules", t] for t in edges]})),
            3,
        )

    def test_p3_cycles_stay_broken(self):
        for source, target in [("daemon", "server"), ("present", "session")]:
            with self.subTest(source=source, target=target):
                self.assertEqual(
                    len(compare_layers({"edges": [[source, target]]})), 1
                )

    def test_repo_ops_and_host_port_stay_independent(self):
        for target in ["server", "workbench", "control", "gitflow", "connections"]:
            with self.subTest(source="repo_ops", target=target):
                self.assertEqual(
                    len(compare_layers({"edges": [["repo_ops", target]]})), 1
                )
        for target in ["server", "workbench"]:
            with self.subTest(source="workbench_host", target=target):
                self.assertEqual(
                    len(compare_layers({"edges": [["workbench_host", target]]})), 1
                )


class SseExtractionTests(unittest.TestCase):
    def test_event_type_insert_is_detected_without_provider_or_test_types(self):
        source = r'''
fn make_event() {
    event.insert("type".into(), json!("judge_decision"));
    entry.insert("type".into(), json!("history_decision"));
    provider.insert("type".into(), json!("input_text"));
    event.insert("type".into(), dynamic);
}
#[cfg(test)]
mod tests {
    fn test_only() { event.insert("type".into(), json!("test_type")); }
}
'''
        self.assertEqual(_sse_inserted_types(source), {"judge_decision", "history_decision"})

    def test_optional_event_fields_are_detected_without_unrelated_maps(self):
        source = r'''
fn emit() {
    copy_optional_fields(e, &mut entry, &["turn_id"]);
    copy_optional_fields(data, &mut event, &["call_id", "thought_id"]);
    copy_optional_fields(data, &mut provider, &["provider_secret"]);
}
#[cfg(test)]
mod tests {
    fn t() { copy_optional_fields(e, &mut event, &["test_only"]); }
}
'''
        self.assertEqual(_sse_optional_copy_fields(source), {"turn_id", "call_id", "thought_id"})


if __name__ == "__main__":
    unittest.main()
