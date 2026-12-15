#!/usr/bin/env python3
"""Unit tests for engines/autorig/blender_rig.py validation, bounds, and atomic export guards."""

import importlib.util
import math
import os
import pathlib
import subprocess
import sys
import tempfile
import types
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
DRIVER_PATH = ROOT / "engines" / "autorig" / "blender_rig.py"


def load_driver():
    spec = importlib.util.spec_from_file_location("blender_rig", DRIVER_PATH)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class FakeBone:
    def __init__(self, name):
        self.name = name
        self.head = (0.0, 0.0, 0.0)
        self.tail = (0.0, 0.0, 0.0)
        self.parent = None
        self.location = (0.0, 0.0, 0.0)
        self.rotation_mode = "XYZ"
        self.rotation_euler = (0.0, 0.0, 0.0)
        self.keyframes = []

    def keyframe_insert(self, data_path, frame):
        self.keyframes.append((data_path, frame, self.location, self.rotation_euler))


class FakeArmatureObj:
    def __init__(self, bone_names):
        self.pose = types.SimpleNamespace(bones={n: FakeBone(n) for n in bone_names})


class FakeVec:
    def __init__(self, x, y, z):
        self.x = x
        self.y = y
        self.z = z


class TestBlenderRigHardening(unittest.TestCase):
    def setUp(self):
        self.mod = load_driver()

    def test_parse_args_accepts_explicit_argv_and_blender_separator(self):
        args = self.mod.parse_args(
            ["blender", "-b", "-P", "blender_rig.py", "--", "--input", "a.glb", "--output", "b.glb"]
        )
        self.assertEqual(args.input, "a.glb")
        self.assertEqual(args.output, "b.glb")
        self.assertEqual(args.preset, "biped")

    def test_validate_options_rejects_bad_preset_clip_and_duplicates(self):
        self.assertEqual(self.mod.validate_options("BIPED", "idle, walk"), ("biped", ["idle", "walk"]))
        self.assertEqual(self.mod.validate_options("generic", "   "), ("generic", []))
        with self.assertRaises(ValueError):
            self.mod.validate_options("dragon", "idle")
        with self.assertRaises(ValueError):
            self.mod.validate_options("biped", "idle,idle")
        with self.assertRaises(ValueError):
            self.mod.validate_options("biped", "idle,dance")

    def test_compute_mesh_bounds_rejects_empty_and_non_finite_coordinates(self):
        with self.assertRaises(ValueError):
            self.mod.compute_mesh_bounds([])
        with self.assertRaises(ValueError):
            self.mod.compute_mesh_bounds([FakeVec(0.0, 0.0, 0.0), FakeVec(float("nan"), 1.0, 1.0)])
        with self.assertRaises(ValueError):
            self.mod.compute_mesh_bounds([FakeVec(0.0, float("inf"), 0.0), FakeVec(1.0, 1.0, 1.0)])
        with self.assertRaises(ValueError):
            self.mod.compute_mesh_bounds([FakeVec(-1e308, 0.0, 0.0), FakeVec(1e308, 1.0, 1.0)])

        bounds = self.mod.compute_mesh_bounds([FakeVec(-1.0, -0.5, 0.0), FakeVec(1.0, 0.5, 2.0)])
        self.assertAlmostEqual(bounds["width"], 2.0)
        self.assertAlmostEqual(bounds["depth"], 1.0)
        self.assertAlmostEqual(bounds["height"], 2.0)
        self.assertAlmostEqual(bounds["mid_x"], 0.0)
        self.assertAlmostEqual(bounds["mid_y"], 0.0)

        # Degenerate flat mesh clamps spans to >= 1e-4 without NaN.
        flat = self.mod.compute_mesh_bounds([FakeVec(3.0, 4.0, 5.0)])
        self.assertEqual(flat["height"], 1e-4)
        self.assertEqual(flat["width"], 1e-4)
        self.assertEqual(flat["depth"], 1e-4)

    def test_synthesize_clip_keyframes_validates_inputs_and_produces_finite_frames(self):
        arm = FakeArmatureObj(["Hips", "Chest", "UpperLeg_L", "UpperLeg_R"])
        with self.assertRaises(ValueError):
            self.mod.synthesize_clip_keyframes(arm, "biped", "idle", 1.8, fps=0)
        with self.assertRaises(ValueError):
            self.mod.synthesize_clip_keyframes(arm, "biped", "idle", float("nan"), fps=30)
        with self.assertRaises(ValueError):
            self.mod.synthesize_clip_keyframes(arm, "biped", "idle", -1.0, fps=30)
        with self.assertRaises(ValueError):
            self.mod.synthesize_clip_keyframes(arm, "dragon", "idle", 1.8, fps=30)
        with self.assertRaises(ValueError):
            self.mod.synthesize_clip_keyframes(arm, "biped", "backflip", 1.8, fps=30)

        self.mod.synthesize_clip_keyframes(arm, "biped", "turnaround", 1.8, fps=30)
        self.assertEqual(len(arm.pose.bones["Hips"].keyframes), 97 * 2)
        for _, _, loc, rot in arm.pose.bones["Hips"].keyframes:
            self.assertTrue(all(math.isfinite(v) for v in loc))
            self.assertTrue(all(math.isfinite(v) for v in rot))

    def test_validate_io_paths_refuses_bad_ext_empty_same_file_and_links(self):
        with tempfile.TemporaryDirectory(prefix="ox-brig-") as tmp:
            root = pathlib.Path(tmp)
            good_in = root / "char.glb"
            good_in.write_bytes(b"glTF\x02\x00\x00\x00")
            good_out = root / "out" / "rigged.glb"

            in_abs, out_abs = self.mod.validate_io_paths(str(good_in), str(good_out))
            self.assertEqual(in_abs, os.path.abspath(str(good_in)))
            self.assertEqual(out_abs, os.path.abspath(str(good_out)))

            # Empty input file refused
            empty_in = root / "empty.glb"
            empty_in.write_bytes(b"")
            with self.assertRaises(ValueError):
                self.mod.validate_io_paths(str(empty_in), str(good_out))

            # Unsupported input extension refused
            bad_ext = root / "mesh.txt"
            bad_ext.write_bytes(b"hello")
            with self.assertRaises(ValueError):
                self.mod.validate_io_paths(str(bad_ext), str(good_out))

            # Non-.glb output extension refused
            with self.assertRaises(ValueError):
                self.mod.validate_io_paths(str(good_in), str(root / "out.obj"))

            # Trailing separator refused
            with self.assertRaises(ValueError):
                self.mod.validate_io_paths(str(good_in) + os.sep, str(good_out))
            with self.assertRaises(ValueError):
                self.mod.validate_io_paths(str(good_in), str(good_out) + os.sep)

            # Same input and output refused
            with self.assertRaises(ValueError):
                self.mod.validate_io_paths(str(good_in), str(good_in))

            # Output pointing to an existing directory refused
            dir_out = root / "dir.glb"
            dir_out.mkdir()
            with self.assertRaises(ValueError):
                self.mod.validate_io_paths(str(good_in), str(dir_out))

            # Link / reparse point parent refused on both Windows (NTFS junction) and Unix (symlink)
            real_dir = root / "real_dir"
            real_dir.mkdir()
            real_mesh = real_dir / "mesh.glb"
            real_mesh.write_bytes(b"glTF\x02\x00\x00\x00")
            linked_dir = root / "linked_dir"
            if os.name == "nt":
                st = subprocess.run(
                    ["cmd.exe", "/c", "mklink", "/J", str(linked_dir), str(real_dir)],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                )
                self.assertEqual(st.returncode, 0, st.stdout)
                try:
                    with self.assertRaises(ValueError):
                        self.mod.validate_io_paths(str(linked_dir / "mesh.glb"), str(good_out))
                    with self.assertRaises(ValueError):
                        self.mod.validate_io_paths(str(good_in), str(linked_dir / "out.glb"))
                finally:
                    subprocess.run(["cmd.exe", "/c", "rmdir", str(linked_dir)], check=False)
            else:
                os.symlink(real_dir, linked_dir)
                with self.assertRaises(ValueError):
                    self.mod.validate_io_paths(str(linked_dir / "mesh.glb"), str(good_out))
                with self.assertRaises(ValueError):
                    self.mod.validate_io_paths(str(good_in), str(linked_dir / "out.glb"))

    def test_atomic_export_glb_replaces_atomically_and_cleans_temp_on_failure(self):
        with tempfile.TemporaryDirectory(prefix="ox-brig-exp-") as tmp:
            out_path = pathlib.Path(tmp) / "nested" / "result.glb"

            def good_writer(tmp_path):
                pathlib.Path(tmp_path).write_bytes(b"glTF\x02\x00\x00\x00RIGGED")

            self.mod.export_glb_atomic(str(out_path), good_writer)
            self.assertEqual(out_path.read_bytes(), b"glTF\x02\x00\x00\x00RIGGED")
            self.assertEqual([p.name for p in out_path.parent.iterdir()], ["result.glb"])

            # Failing writer must leave previous output intact and leave zero temp files behind.
            def bad_writer(tmp_path):
                pathlib.Path(tmp_path).write_bytes(b"partial")
                raise RuntimeError("simulated export crash")

            with self.assertRaises(RuntimeError):
                self.mod.export_glb_atomic(str(out_path), bad_writer)
            self.assertEqual(out_path.read_bytes(), b"glTF\x02\x00\x00\x00RIGGED")
            self.assertEqual([p.name for p in out_path.parent.iterdir()], ["result.glb"])

    def test_darwin_system_root_symlinks_allowed_but_other_links_rejected(self):
        from unittest import mock

        with mock.patch.object(self.mod.sys, "platform", "darwin"):
            with mock.patch.object(self.mod.os, "readlink", side_effect=lambda p: {
                "/var": "private/var",
                "/tmp": "private/tmp",
                "/etc": "/private/etc",
                "/Users/attacker/link": "/private/var",
            }[p]):
                self.assertTrue(self.mod._is_darwin_system_root_symlink("/var"))
                self.assertTrue(self.mod._is_darwin_system_root_symlink("/tmp"))
                self.assertTrue(self.mod._is_darwin_system_root_symlink("/etc"))
                self.assertFalse(self.mod._is_darwin_system_root_symlink("/Users/attacker/link"))
            with mock.patch.object(self.mod.os, "readlink", return_value="/evil"):
                self.assertFalse(self.mod._is_darwin_system_root_symlink("/var"))

        with mock.patch.object(self.mod.sys, "platform", "linux"):
            with mock.patch.object(self.mod.os, "readlink", return_value="private/var"):
                self.assertFalse(self.mod._is_darwin_system_root_symlink("/var"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
