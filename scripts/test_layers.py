"""Regression tests for non-waivable dependency direction rules."""
import sys
import unittest

sys.dont_write_bytecode = True

from check_boundaries import compare_layers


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

    def test_repo_ops_and_host_port_stay_independent(self):
        for target in ["server", "workbench", "control", "gitflow"]:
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
