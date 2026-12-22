#!/usr/bin/env python3
"""Check the packaged HID descriptors without opening a device or ConfigFS."""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "packaging/hidg/configfs-hidg.sh"
SOURCE = HELPER.read_text()


@dataclass
class Field:
    kind: str
    offset: int
    size: int
    count: int
    flags: int
    usage_page: int
    usages: tuple
    usage_minimum: int | None
    usage_maximum: int | None
    logical_minimum: int
    logical_maximum: int
    logical_maximum_width: int

    @property
    def bits(self):
        return self.size * self.count


def extract_descriptors():
    commands = SOURCE.replace("\\\n", " ")
    descriptors = {}
    lengths = {}
    for match in re.finditer(
        r'^\s*write_descriptor "\$GADGET_DIR/functions/hid\.([a-z]+)/report_desc"'
        r"[ \t]+([0-9a-fA-Fx \t]+)$",
        commands,
        re.MULTILINE,
    ):
        name, values = match.groups()
        descriptors[name] = bytes(int(value, 16) for value in values.split())
    for match in re.finditer(
        r"^\s*write_value '(\d+)' "
        r'"\$GADGET_DIR/functions/hid\.([a-z]+)/report_length"$',
        commands,
        re.MULTILINE,
    ):
        length, name = match.groups()
        lengths[name] = int(length)
    if set(descriptors) != {"keyboard", "mouse"} or set(lengths) != set(descriptors):
        raise ValueError("expected one keyboard and one mouse descriptor and length")
    return descriptors, lengths


def parse_descriptor(descriptor):
    globals_ = {
        "usage_page": 0,
        "logical_minimum": 0,
        "logical_maximum": 0,
        "logical_maximum_width": 0,
        "size": 0,
        "count": 0,
    }
    global_stack = []
    locals_ = {"usages": [], "usage_minimum": None, "usage_maximum": None}
    offsets = {"input": 0, "output": 0, "feature": 0}
    fields = []
    collections = 0
    index = 0
    while index < len(descriptor):
        prefix = descriptor[index]
        index += 1
        if prefix == 0xFE:
            raise ValueError("long items are unsupported in these descriptors")
        size = (0, 1, 2, 4)[prefix & 3]
        if index + size > len(descriptor):
            raise ValueError("truncated HID item")
        raw = descriptor[index : index + size]
        index += size
        value = int.from_bytes(raw, "little")
        signed = int.from_bytes(raw, "little", signed=True)
        item_type = (prefix >> 2) & 3
        tag = prefix >> 4
        if item_type == 1:
            if tag == 0:
                globals_["usage_page"] = value
            elif tag == 1:
                globals_["logical_minimum"] = signed
            elif tag == 2:
                globals_["logical_maximum"] = signed if globals_["logical_minimum"] < 0 else value
                globals_["logical_maximum_width"] = size
            elif tag == 7:
                globals_["size"] = value
            elif tag == 8:
                raise ValueError("report IDs would change the expected report layout")
            elif tag == 9:
                globals_["count"] = value
            elif tag == 10:
                global_stack.append(globals_.copy())
            elif tag == 11:
                globals_ = global_stack.pop()
            else:
                raise ValueError(f"unexpected global item {tag}")
        elif item_type == 2:
            if tag == 0:
                locals_["usages"].append(value)
            elif tag == 1:
                locals_["usage_minimum"] = value
            elif tag == 2:
                locals_["usage_maximum"] = value
            else:
                raise ValueError(f"unexpected local item {tag}")
        elif item_type == 0:
            if tag in (8, 9, 11):
                kind = {8: "input", 9: "output", 11: "feature"}[tag]
                field = Field(
                    kind=kind,
                    offset=offsets[kind],
                    flags=value,
                    usages=tuple(locals_["usages"]),
                    usage_minimum=locals_["usage_minimum"],
                    usage_maximum=locals_["usage_maximum"],
                    **globals_,
                )
                fields.append(field)
                offsets[kind] += field.bits
            elif tag == 10:
                collections += 1
            elif tag == 12:
                collections -= 1
                if collections < 0:
                    raise ValueError("unbalanced HID collection")
            else:
                raise ValueError(f"unexpected main item {tag}")
            locals_ = {"usages": [], "usage_minimum": None, "usage_maximum": None}
        else:
            raise ValueError("reserved HID item type")
    if collections or global_stack:
        raise ValueError("unbalanced HID descriptor")
    return fields, offsets


class DescriptorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.descriptors, cls.lengths = extract_descriptors()

    def test_input_lengths_match_configured_reports(self):
        for name, expected_bits in (("keyboard", 64), ("mouse", 32)):
            with self.subTest(name=name):
                _, offsets = parse_descriptor(self.descriptors[name])
                self.assertEqual(offsets["input"], expected_bits)
                self.assertEqual(self.lengths[name] * 8, expected_bits)
                self.assertEqual(offsets["feature"], 0)

    def test_keyboard_modifiers_and_key_usage_range(self):
        fields, _ = parse_descriptor(self.descriptors["keyboard"])
        inputs = [field for field in fields if field.kind == "input"]
        self.assertEqual(len(inputs), 3)
        modifiers, reserved, keys = inputs
        self.assertEqual(
            (modifiers.offset, modifiers.size, modifiers.count, modifiers.flags),
            (0, 1, 8, 2),
        )
        self.assertEqual(
            (modifiers.usage_page, modifiers.usage_minimum, modifiers.usage_maximum),
            (7, 0xE0, 0xE7),
        )
        self.assertEqual((reserved.offset, reserved.bits, reserved.flags), (8, 8, 3))
        self.assertEqual((keys.offset, keys.size, keys.count, keys.flags), (16, 8, 6, 0))
        self.assertEqual((keys.usage_page, keys.usage_minimum, keys.usage_maximum), (7, 0, 0xDD))
        self.assertEqual((keys.logical_minimum, keys.logical_maximum), (0, 0xDD))
        self.assertEqual(keys.logical_maximum_width, 2)

    def test_keyboard_led_output(self):
        fields, offsets = parse_descriptor(self.descriptors["keyboard"])
        outputs = [field for field in fields if field.kind == "output"]
        self.assertEqual(offsets["output"], 8)
        self.assertEqual(len(outputs), 2)
        leds, padding = outputs
        self.assertEqual((leds.offset, leds.size, leds.count, leds.flags), (0, 1, 5, 2))
        self.assertEqual((leds.usage_page, leds.usage_minimum, leds.usage_maximum), (8, 1, 5))
        self.assertEqual((leds.logical_minimum, leds.logical_maximum), (0, 1))
        self.assertEqual((padding.offset, padding.bits, padding.flags), (5, 3, 3))

    def test_mouse_buttons_and_relative_axes(self):
        fields, offsets = parse_descriptor(self.descriptors["mouse"])
        self.assertEqual(offsets["output"], 0)
        self.assertEqual(len(fields), 3)
        buttons, padding, axes = fields
        self.assertEqual((buttons.offset, buttons.size, buttons.count, buttons.flags), (0, 1, 3, 2))
        self.assertEqual((buttons.usage_page, buttons.usage_minimum, buttons.usage_maximum), (9, 1, 3))
        self.assertEqual((padding.offset, padding.bits, padding.flags), (3, 5, 3))
        self.assertEqual((axes.offset, axes.size, axes.count, axes.flags), (8, 8, 3, 6))
        self.assertEqual((axes.usage_page, axes.usages), (1, (0x30, 0x31, 0x38)))
        self.assertEqual((axes.logical_minimum, axes.logical_maximum), (-127, 127))

    def test_parser_rejects_truncated_items(self):
        with self.assertRaises(ValueError):
            parse_descriptor(bytes((0x26, 0xDD)))


class HelperDryRunTests(unittest.TestCase):
    def run_helper(self, root, name, action):
        environment = {key: value for key, value in os.environ.items() if not key.startswith("OHMYKVM_")}
        environment.update(OHMYKVM_CONFIGFS_ROOT=str(root), OHMYKVM_HID_GADGET=name)
        return subprocess.run(
            ["bash", str(HELPER), "--dry-run", action],
            env=environment,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_safe_names_and_teardown_order(self):
        with tempfile.TemporaryDirectory(prefix="ohmykvm-hid-test-") as temporary:
            root = Path(temporary) / "configfs"
            for name in ("ohmykvm", "ohmykvm-test_1.2"):
                for action in ("setup", "teardown"):
                    with self.subTest(name=name, action=action):
                        result = self.run_helper(root, name, action)
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertFalse(root.exists(), "dry run created a filesystem entry")
                        if action == "teardown":
                            self.assertIn("+ rm -f ", result.stdout)
                            self.assertEqual(result.stdout.count("+ rmdir "), 6)
                            self.assertLess(result.stdout.index("+ rm -f "), result.stdout.index("+ rmdir "))
                            self.assertNotIn("rm -rf", result.stdout)

    def test_unsafe_names_are_rejected_before_any_operations(self):
        with tempfile.TemporaryDirectory(prefix="ohmykvm-hid-test-") as temporary:
            root = Path(temporary) / "configfs"
            for name in ("", ".", "..", "../escape", "a/../../escape", "/tmp/escape", "a/b", "a b", "a\nb", "-option"):
                for action in ("setup", "teardown"):
                    with self.subTest(name=name, action=action):
                        result = self.run_helper(root, name, action)
                        self.assertEqual(result.returncode, 2)
                        self.assertIn("invalid gadget name", result.stderr)
                        self.assertEqual(result.stdout, "")
                        self.assertFalse(root.exists())

    def test_unbind_writes_a_newline_only_when_bound(self):
        with tempfile.TemporaryDirectory(prefix="ohmykvm-hid-test-") as temporary:
            udc = Path(temporary) / "UDC"
            for initial, expected in ((b"fcc00000.usb\n", b"\n"), (b"", b"")):
                udc.write_bytes(initial)
                subprocess.run(
                    ["bash", "-c", 'source "$1" --dry-run teardown >/dev/null; '
                     'GADGET_DIR=$2; DRY_RUN=0; unbind_udc', "test", str(HELPER), temporary],
                    check=True,
                )
                self.assertEqual(udc.read_bytes(), expected)

    def test_node_check_rejects_wrong_device_and_symlinks(self):
        with tempfile.TemporaryDirectory(prefix="ohmykvm-hid-test-") as temporary:
            root = Path(temporary)
            (root / "link").symlink_to("/dev/null")
            for identifier, node, allowed in (
                ("240:0", "/dev/null", True),
                ("240:1", "/dev/null", False),
                ("240:0", root / "link", False),
                ("240:0", root / "dev", False),
            ):
                (root / "dev").write_text(identifier + "\n")
                result = subprocess.run(
                    ["bash", "-c", 'source "$1" --dry-run setup >/dev/null; '
                     'stat() { echo 240:0; }; verify_node "$2" "$3"', "test", str(HELPER), root, node],
                    capture_output=True,
                )
                self.assertEqual(result.returncode == 0, allowed, result.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
