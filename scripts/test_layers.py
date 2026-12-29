"""Regression tests for non-waivable dependency direction rules."""
import sys
import unittest

sys.dont_write_bytecode = True

from check_boundaries import compare_layers, module_edges, strip_rust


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
                self.assertEqual(len(compare_layers({"edges": [["workbench_state_rules", target] for target in edges]})), len(expected))

    def test_config_rules_break_connections_workbench_cycle(self):
        self.assertEqual(
            len(compare_layers({"edges": [["connections", "workbench"]]})), 1
        )
        allowed = [
            ["connections", "config_rules"],
            ["connections", "repo_ops"],
            ["workbench", "config_rules"],
            ["config_rules", "compaction"],
            ["config_rules", "judge"],
            ["config_rules", "memory"],
            ["config_rules", "providers"],
            ["config_rules", "repo_ops"],
        ]
        self.assertEqual(compare_layers({"edges": allowed}), [])
        for target in ["workbench", "connections", "server", "ui", "cli", "control", "session", "new_module"]:
            with self.subTest(target=target):
                self.assertEqual(
                    len(compare_layers({"edges": [["config_rules", target]]})), 1
                )
        modules = {"config_rules", "workbench", "server"}
        edges = module_edges("config_rules", strip_rust("use super::{workbench, *};"), modules)
        self.assertEqual(edges, {"workbench", "wildcard_root_import"})
        self.assertEqual(
            len(compare_layers({"edges": [["config_rules", t] for t in edges]})),
            2,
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


if __name__ == "__main__":
    unittest.main()
