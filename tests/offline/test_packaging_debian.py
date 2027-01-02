#!/usr/bin/env python3
"""Offline validation tests for packaging/debian/ DKMS packaging."""
from __future__ import annotations

import gzip
import os
from io import BytesIO
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zlib

if __package__:
    from ._process_group import run_process_group
else:
    from _process_group import run_process_group

REPO_ROOT = Path(__file__).resolve().parents[2]
DEB_DIR = REPO_ROOT / "packaging/debian"
SUBPROCESS_TIMEOUT = 120


def _run(cmd: list[str], *, check: bool = False, **kwargs: object) -> subprocess.CompletedProcess[object]:
    return run_process_group(cmd, check=check, timeout=SUBPROCESS_TIMEOUT, **kwargs)


class ProcessGroupRunnerTests(unittest.TestCase):
    def test_import_as_package(self):
        subprocess.run(
            [sys.executable, "-c", "import tests.offline.test_packaging_debian"],
            cwd=REPO_ROOT, check=True, timeout=SUBPROCESS_TIMEOUT,
        )

    def test_runner_uses_group_cleanup(self):
        argv = ["unused"]
        with patch.object(sys.modules[__name__], "run_process_group") as runner:
            result = _run(argv, check=True, capture_output=True)
        runner.assert_called_once_with(argv, check=True, timeout=SUBPROCESS_TIMEOUT,
                                       capture_output=True)
        self.assertIs(result, runner.return_value)


def _parse_kv_file(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        out[k.strip()] = v.strip()
    return out


def _parse_deb822_paragraphs(text: str) -> list[dict[str, str]]:
    paragraphs: list[dict[str, str]] = []
    current: dict[str, str] = {}
    last_key: str | None = None
    for raw in text.splitlines():
        if raw.startswith("#"):
            continue
        if not raw.strip():
            if current:
                paragraphs.append(current)
                current = {}
                last_key = None
            continue
        if raw[0] in (" ", "\t"):
            assert last_key is not None, f"continuation line without key: {raw!r}"
            current[last_key] += "\n" + raw
        else:
            key, val = raw.split(":", 1)
            current[key.strip()] = val.strip()
            last_key = key.strip()
    if current:
        paragraphs.append(current)
    return paragraphs


def _non_comment_lines(text: str) -> list[str]:
    return [
        line.strip()
        for line in text.splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]


def _render_installer_udev_rules() -> str:
    return _run(
        ["bash", "-euo", "pipefail", "-c", "source tools/install_host_helpers.sh; nvdriver_udev_rules 1"],
        cwd=REPO_ROOT, check=True, capture_output=True, text=True,
    ).stdout


class DebianPackagingTests(unittest.TestCase):
    def assert_control_postinst(self, control_archive: bytes, package_name: str) -> None:
        with tarfile.open(fileobj=BytesIO(control_archive), mode="r:") as control_files:
            postinst = next(
                (
                    member
                    for member in control_files
                    if (
                        member.name in ("postinst", "./postinst")
                        and member.isfile()
                        and member.size > 0
                        and member.mode & 0o111
                    )
                ),
                None,
            )
            self.assertTrue(
                postinst is not None and postinst.offset_data + postinst.size <= len(control_archive),
                f"missing, empty, non-executable, or truncated postinst in control archive of {package_name}",
            )

    def test_control_postinst_payload_across_tar_block_boundaries(self) -> None:
        for size in (511, 512, 513):
            with self.subTest(size=size):
                archive_bytes = BytesIO()
                with tarfile.open(fileobj=archive_bytes, mode="w") as archive:
                    archive.addfile(tarfile.TarInfo("./control"))
                    postinst = tarfile.TarInfo("./postinst")
                    postinst.mode = 0o755
                    postinst.size = size
                    archive.addfile(postinst, BytesIO(b"x" * size))
                    archive.addfile(tarfile.TarInfo("./prerm"))

                control_archive = archive_bytes.getvalue()
                self.assert_control_postinst(control_archive, "fixture.deb")
                with tarfile.open(fileobj=BytesIO(control_archive), mode="r:") as archive:
                    payload_end = archive.getmember("./postinst").offset_data + size
                with self.assertRaisesRegex(AssertionError, r"truncated postinst.*fixture\.deb"):
                    self.assert_control_postinst(control_archive[:payload_end - 1], "fixture.deb")

    def test_required_files_exist(self) -> None:
        for rel in (
            "control",
            "changelog",
            "copyright",
            "rules",
            "source/format",
            "nvdriver.conf",
            "README.md",
        ):
            self.assertTrue((DEB_DIR / rel).is_file(), f"missing packaging/debian/{rel}")
        # Generated from root dkms.conf and shared installer policy during package build (AGENTS.md §4).
        self.assertFalse(
            (DEB_DIR / "nvdriver-dkms.dkms").exists(),
            "packaging/debian/nvdriver-dkms.dkms must be generated, not duplicated",
        )
        self.assertFalse(
            (DEB_DIR / "70-nvdriver.rules").exists(),
            "packaging/debian/70-nvdriver.rules must be generated from shared installer policy, not duplicated",
        )

    def test_changelog_version_matches_dkms_conf(self) -> None:
        dkms = _parse_kv_file((REPO_ROOT / "dkms.conf").read_text(encoding="utf-8"))
        expected = dkms["PACKAGE_VERSION"].strip('"')

        changelog_path = DEB_DIR / "changelog"
        first_line = changelog_path.read_text(encoding="utf-8").splitlines()[0]
        match = re.match(r"^nvdriver \(([^)-]+)-[^)]+\) ", first_line)
        self.assertIsNotNone(match, f"unexpected changelog header: {first_line!r}")
        assert match is not None
        self.assertEqual(match.group(1), expected)

        if shutil.which("dpkg-parsechangelog"):
            proc = _run(
                ["dpkg-parsechangelog", "-l", str(changelog_path), "-S", "Version"],
                check=True,
                capture_output=True,
                text=True,
            )
            upstream = proc.stdout.strip().split("-", 1)[0]
            self.assertEqual(upstream, expected)

    def test_control_deb822_fields(self) -> None:
        paragraphs = _parse_deb822_paragraphs(
            (DEB_DIR / "control").read_text(encoding="utf-8")
        )
        self.assertEqual(len(paragraphs), 2)
        src, pkg = paragraphs
        self.assertTrue(src.get("Maintainer", "").strip(), "missing source Maintainer")
        self.assertTrue(pkg.get("Description", "").partition("\n")[0].strip(), "missing binary Description")
        self.assertEqual(src["Source"], "nvdriver")
        build_dependencies = {" ".join(clause.split()) for clause in src["Build-Depends"].split(",")}
        self.assertIn("dh-sequence-dkms", build_dependencies)
        self.assertIn("debhelper-compat (= 13)", build_dependencies)
        self.assertEqual(pkg["Package"], "nvdriver-dkms")
        archs = pkg["Architecture"].split()
        self.assertIn("amd64", archs)
        self.assertIn("arm64", archs)
        runtime_dependencies = {clause.strip() for clause in pkg["Depends"].split(",")}
        for dependency in ("dkms", "build-essential", "binutils", "kmod", "python3"):
            self.assertIn(dependency, runtime_dependencies, f"missing binary Depends: {dependency}")

    def test_rules_executable_tabs_and_required_sources(self) -> None:
        rules_path = DEB_DIR / "rules"
        self.assertTrue(os.access(rules_path, os.X_OK), "packaging/debian/rules must be executable")
        text = rules_path.read_text(encoding="utf-8")
        targets: dict[str, list[str]] = {}
        current_target: str | None = None
        for lineno, line in enumerate(text.splitlines(), start=1):
            if not line.strip() or line.lstrip().startswith("#") or line.startswith("include "):
                continue
            if re.match(r"^[A-Za-z0-9_.%-]+\s*:=", line):
                current_target = None
                continue
            target_match = re.match(r"^([A-Za-z0-9_.%-]+):", line)
            if target_match:
                current_target = target_match.group(1)
                targets.setdefault(current_target, [])
                continue
            if current_target is not None:
                self.assertTrue(
                    line.startswith("\t"),
                    f"packaging/debian/rules:{lineno} recipe line must start with a tab: {line!r}",
                )
                targets[current_target].append(line.strip())

        self.assertIn("override_dh_auto_clean", targets)
        rm_operands: set[str] = set()
        for recipe in targets["override_dh_auto_clean"]:
            tokens = recipe.split()
            self.assertNotIn("make", tokens)
            self.assertNotIn("$(MAKE)", recipe)
            self.assertNotIn("dh_auto_clean", recipe)
            if tokens and tokens[0] == "rm":
                rm_operands.update(tok for tok in tokens[1:] if not tok.startswith("-"))
        self.assertIn("debian/nvdriver-dkms.dkms", rm_operands)
        self.assertIn("debian/nvdriver-dkms.dkms.tmp", rm_operands)
        self.assertIn("debian/70-nvdriver.rules", rm_operands)
        self.assertIn("debian/70-nvdriver.rules.tmp", rm_operands)
        self.assertIn("override_dh_dkms", targets)
        dkms_recipes = targets["override_dh_dkms"]
        gen_idx = next(
            (i for i, r in enumerate(dkms_recipes) if "dkms.conf" in r and "debian/nvdriver-dkms.dkms" in r),
            None,
        )
        self.assertIsNotNone(gen_idx, "override_dh_dkms must generate debian/nvdriver-dkms.dkms from root dkms.conf")
        dh_dkms_idx = dkms_recipes.index("dh_dkms -V $(DEB_VERSION_UPSTREAM)")
        assert gen_idx is not None
        self.assertLess(gen_idx, dh_dkms_idx, "dkms.conf generation must precede dh_dkms")

        install_recipes = targets["override_dh_auto_install"]
        cp_sources: set[str] = set()
        install_sources: dict[str, set[str]] = {}
        find_delete_lines: list[str] = []
        created_dirs: set[str] = set()
        for recipe in install_recipes:
            tokens = recipe.split()
            if tokens[:2] == ["cp", "-a"]:
                cp_sources.update(tokens[2:-1])
            elif tokens[0] == "install":
                # Drop flags and their option arguments (e.g., -m 0644, -d, -D).
                operands: list[str] = []
                i = 1
                is_dir_create = False
                while i < len(tokens):
                    if tokens[i] == "-m":
                        i += 2
                        continue
                    if tokens[i] == "-d":
                        is_dir_create = True
                        i += 1
                        continue
                    if tokens[i] == "-D":
                        i += 1
                        continue
                    operands.append(tokens[i])
                    i += 1
                if is_dir_create:
                    created_dirs.update(operands)
                elif len(operands) >= 2:
                    dest = operands[-1]
                    install_sources.setdefault(dest, set()).update(operands[:-1])
            elif tokens[0] == "find" and "-delete" in tokens:
                find_delete_lines.append(recipe)

        self.assertEqual(cp_sources, {"src", "kernel-open"})
        self.assertIn("$(SRC_DEST)/reports", created_dirs)
        self.assertEqual(
            install_sources["$(SRC_DEST)/"],
            {
                "Makefile",
                "utils.mk",
                "version.mk",
                "Cargo.toml",
                "Cargo.lock",
                "rust-toolchain.toml",
            },
        )
        self.assertEqual(
            install_sources["$(SRC_DEST)/tools/"],
            {
                "tools/check_kernel_module.py",
                "tools/check_uvm_symbol_conformance.py",
                "tools/check_modeset_symbol_conformance.py",
                "tools/timer-timeout-build-product.py",
                "tools/prepare_kernel_archive.py",
                "tools/bridge_modversions.py",
                "tools/stock_abi.py",
            },
        )
        self.assertIn(
            "debian/$(PKG)/usr/lib/udev/rules.d/70-nvdriver.rules",
            install_sources,
        )
        udev_gen_idx = next(
            (i for i, r in enumerate(install_recipes) if "tools/generate_package_udev_rules.sh" in r and "debian/70-nvdriver.rules" in r),
            None,
        )
        udev_install_idx = next(
            (
                i
                for i, r in enumerate(install_recipes)
                if r.startswith("install ") and "debian/$(PKG)/usr/lib/udev/rules.d/70-nvdriver.rules" in r
            ),
            None,
        )
        self.assertIsNotNone(udev_gen_idx, "override_dh_auto_install must generate debian/70-nvdriver.rules from shared installer policy")
        self.assertIsNotNone(udev_install_idx, "override_dh_auto_install must install debian/70-nvdriver.rules")
        assert udev_gen_idx is not None and udev_install_idx is not None
        self.assertLess(udev_gen_idx, udev_install_idx, "70-nvdriver.rules generation must precede install")
        self.assertNotIn("dkms.conf", install_sources.get("$(SRC_DEST)/", set()))
        self.assertTrue(
            any("*.o_binary" in line and "Module.symvers" in line for line in find_delete_lines),
            f"find -delete command must prune *.o_binary and Module.symvers: {find_delete_lines!r}",
        )

    def test_dkms_config_matches_root_dkms_conf(self) -> None:
        rules_text = (DEB_DIR / "rules").read_text(encoding="utf-8")
        awk_match = re.search(
            r"^\tawk '([^']+)' dkms\.conf > debian/nvdriver-dkms\.dkms\.tmp && mv debian/nvdriver-dkms\.dkms\.tmp debian/nvdriver-dkms\.dkms$",
            rules_text,
            re.MULTILINE,
        )
        self.assertIsNotNone(awk_match, "could not find dkms.conf generation command in override_dh_dkms")
        assert awk_match is not None
        awk_program = awk_match.group(1)

        root_dkms_path = REPO_ROOT / "dkms.conf"
        gen = _run(
            ["awk", awk_program, str(root_dkms_path)],
            check=True,
            capture_output=True,
            text=True,
        )
        root_dkms = _parse_kv_file(root_dkms_path.read_text(encoding="utf-8"))
        deb_dkms = _parse_kv_file(gen.stdout)
        self.assertEqual(deb_dkms["PACKAGE_VERSION"], '"#MODULE_VERSION#"')
        self.assertEqual(set(deb_dkms.keys()), set(root_dkms.keys()))
        for key in root_dkms:
            if key == "PACKAGE_VERSION":
                continue
            self.assertEqual(deb_dkms[key], root_dkms[key], f"mismatch for {key}")

        with tempfile.TemporaryDirectory() as td:
            missing = Path(td) / "missing.conf"
            missing.write_text('PACKAGE_NAME="nvdriver"\n', encoding="utf-8")
            self.assertNotEqual(
                _run(["awk", awk_program, str(missing)], capture_output=True, check=False).returncode,
                0,
            )
            dup = Path(td) / "dup.conf"
            dup.write_text(
                'PACKAGE_VERSION="0.4.0"\nPACKAGE_VERSION="0.4.1"\n',
                encoding="utf-8",
            )
            self.assertNotEqual(
                _run(["awk", awk_program, str(dup)], capture_output=True, check=False).returncode,
                0,
            )

    def test_readme_uses_isolated_build_dir(self) -> None:
        readme = (DEB_DIR / "README.md").read_text(encoding="utf-8")
        self.assertIn("mktemp -d", readme)
        self.assertNotIn("cp -a packaging/debian debian", readme)
        self.assertNotRegex(readme, r"(?m)^rm -rf debian\s*$")
        cp_match = re.search(r'^\s*cp -a (.+) "\$BUILD_DIR/src/"(?:\s*&&)?$', readme, re.MULTILINE)
        self.assertIsNotNone(cp_match, "README.md must copy required sources into $BUILD_DIR/src/")
        assert cp_match is not None
        copied = set(cp_match.group(1).split())
        self.assertIn("dkms.conf", copied)
        self.assertIn("install.sh", copied)
        self.assertIn('BUILD_DIR="$(mktemp -d)" && : "${BUILD_DIR:?mktemp -d failed}" &&', readme)
        self.assertIn(': "${BUILD_DIR:?BUILD_DIR is not set}" && sudo dpkg -i "$BUILD_DIR"/nvdriver-dkms_*.deb', readme)
        self.assertIn(': "${BUILD_DIR:?BUILD_DIR is not set}" && rm -rf "$BUILD_DIR"', readme)

    @unittest.skipUnless(
        shutil.which("dpkg-buildpackage") and shutil.which("dh_dkms") and shutil.which("dpkg-deb"),
        "requires dpkg-buildpackage, dh_dkms, and dpkg-deb",
    )
    def test_dpkg_buildpackage_smoke(self) -> None:
        root_dkms = _parse_kv_file((REPO_ROOT / "dkms.conf").read_text(encoding="utf-8"))
        version = root_dkms["PACKAGE_VERSION"].strip('"')
        with tempfile.TemporaryDirectory() as td:
            build_root = Path(td)
            src_dir = build_root / "src"
            src_dir.mkdir()
            for item in (
                "Makefile",
                "utils.mk",
                "version.mk",
                "Cargo.toml",
                "Cargo.lock",
                "rust-toolchain.toml",
                "dkms.conf",
                "install.sh",
                "src",
                "kernel-open",
                "tools",
            ):
                src = REPO_ROOT / item
                dst = src_dir / item
                if src.is_dir():
                    shutil.copytree(src, dst, symlinks=True)
                else:
                    shutil.copy2(src, dst)
            shutil.copytree(DEB_DIR, src_dir / "debian", symlinks=True)
            # Add a prerequisite to the copied rules; the existing dh recipe still runs.
            with (src_dir / "debian/rules").open("a", encoding="utf-8") as rules:
                rules.write(
                    "\n.PHONY: record-test-host-arch\n"
                    "binary: record-test-host-arch\n"
                    "record-test-host-arch:\n"
                    '\tprintf "%s\\n" "$$DEB_HOST_ARCH" > ../build-host-arch\n'
                )
            _run(
                ["dpkg-buildpackage", "-b", "-us", "-uc"],
                cwd=src_dir,
                check=True,
                capture_output=True,
                text=True,
            )
            debs = list(build_root.glob("nvdriver-dkms_*.deb"))
            self.assertEqual(len(debs), 1, f"expected one built .deb, got {debs}")
            host_arch = (build_root / "build-host-arch").read_text(encoding="utf-8").strip()
            self.assertTrue(host_arch, "dpkg-buildpackage did not export DEB_HOST_ARCH")
            package_arch = _run(
                ["dpkg-deb", "-f", str(debs[0]), "Architecture"],
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            self.assertEqual(package_arch, host_arch, f"Architecture of {debs[0].name}")
            changelog_version = _run(
                ["dpkg-parsechangelog", "-S", "Version"],
                cwd=src_dir,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            package_version = _run(
                ["dpkg-deb", "-f", str(debs[0]), "Version"],
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            self.assertEqual(package_version, changelog_version, f"Version of {debs[0].name}")
            contents = _run(
                ["dpkg-deb", "-c", str(debs[0])],
                check=True,
                capture_output=True,
                text=True,
            ).stdout
            for expected_path in (
                f"usr/src/nvdriver-{version}/dkms.conf",
                f"usr/src/nvdriver-{version}/Makefile",
                f"usr/src/nvdriver-{version}/utils.mk",
                f"usr/src/nvdriver-{version}/version.mk",
                f"usr/src/nvdriver-{version}/Cargo.toml",
                f"usr/src/nvdriver-{version}/Cargo.lock",
                f"usr/src/nvdriver-{version}/rust-toolchain.toml",
                f"usr/src/nvdriver-{version}/tools/check_kernel_module.py",
                f"usr/src/nvdriver-{version}/tools/check_uvm_symbol_conformance.py",
                f"usr/src/nvdriver-{version}/tools/check_modeset_symbol_conformance.py",
                f"usr/src/nvdriver-{version}/tools/timer-timeout-build-product.py",
                f"usr/src/nvdriver-{version}/tools/prepare_kernel_archive.py",
                f"usr/src/nvdriver-{version}/tools/bridge_modversions.py",
                f"usr/src/nvdriver-{version}/tools/stock_abi.py",
                "usr/lib/udev/rules.d/70-nvdriver.rules",
                "etc/modprobe.d/nvdriver.conf",
            ):
                self.assertIn(expected_path, contents)
            control_archive = _run(
                ["dpkg-deb", "--ctrl-tarfile", str(debs[0])],
                check=True,
                capture_output=True,
            ).stdout
            self.assert_control_postinst(control_archive, debs[0].name)
            extract_dir = build_root / "extract"
            _run(["dpkg-deb", "-x", str(debs[0]), str(extract_dir)], check=True)
            source_dir = extract_dir / f"usr/src/nvdriver-{version}"
            for name in ("kernel-open/compat_probes.mk", "utils.mk", "version.mk"):
                include = source_dir / name
                self.assertTrue(
                    include.is_file() and include.stat().st_size > 0,
                    f"missing or empty required DKMS include: {include}",
                )
            packaged_dkms = _parse_kv_file(
                (source_dir / "dkms.conf").read_text(encoding="utf-8")
            )
            self.assertEqual(packaged_dkms["PACKAGE_VERSION"], f'"{version}"')
            self.assertEqual(packaged_dkms["MAKE[0]"], root_dkms["MAKE[0]"])
            packaged_udev = (
                extract_dir / "usr/lib/udev/rules.d/70-nvdriver.rules"
            ).read_text(encoding="utf-8")
            changelog = extract_dir / "usr/share/doc/nvdriver-dkms/changelog.Debian.gz"
            version_header = re.compile(r"^nvdriver \(([^)]+)\) ")
            expected_version = version_header.match((src_dir / "debian/changelog").read_text(encoding="utf-8"))
            self.assertIsNotNone(expected_version, "missing version in staged Debian changelog")
            try:
                with gzip.open(changelog, "rt", encoding="utf-8") as handle:
                    packaged_version = version_header.match(handle.read())
            except (OSError, EOFError, UnicodeError, zlib.error) as exc:
                self.fail(f"cannot read {changelog}: {exc}")
            self.assertIsNotNone(packaged_version, f"missing version in {changelog.name}")
            self.assertEqual(packaged_version[1], expected_version[1], f"version in {changelog.name}")
            self.assertEqual(
                _non_comment_lines(packaged_udev),
                _non_comment_lines(_render_installer_udev_rules()),
            )
            copyright_file = extract_dir / "usr/share/doc/nvdriver-dkms/copyright"
            self.assertTrue(
                copyright_file.is_file() and copyright_file.read_text(encoding="utf-8").strip(),
                "missing or empty usr/share/doc/nvdriver-dkms/copyright in binary package",
            )

    def test_udev_rules_match_shared_installer_policy(self) -> None:
        self.assertIn("bash tools/generate_package_udev_rules.sh > debian/70-nvdriver.rules.tmp && mv debian/70-nvdriver.rules.tmp debian/70-nvdriver.rules", (DEB_DIR / "rules").read_text(encoding="utf-8"))
        generator = REPO_ROOT / "tools/generate_package_udev_rules.sh"
        gen = _run(["bash", str(generator)], check=True, capture_output=True, text=True)
        self.assertIn("nvdriver-dkms", gen.stdout.splitlines()[0])
        self.assertEqual(_non_comment_lines(gen.stdout), _non_comment_lines(_render_installer_udev_rules()))
        self.assertEqual(gen.stdout.count("SYMLINK+="), 4)
        self.assertEqual(len(_non_comment_lines(gen.stdout)), 7)
        with tempfile.TemporaryDirectory() as td:
            fixture = Path(td)
            copy = fixture / generator.name
            shutil.copyfile(generator, copy)
            helper = fixture / "install_host_helpers.sh"
            for content in (None, "nvdriver_udev_rules() { :; }", "nvdriver_udev_rules() { echo '# Managed by nvdriver test'; }", "nvdriver_udev_rules() { return 1; }"):
                with self.subTest(content=content):
                    if content is not None:
                        helper.write_text(content)
                    result = _run(["bash", str(copy)], capture_output=True, text=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout, "")

    def test_modprobe_default_does_not_blacklist_stock_nvidia(self) -> None:
        forbidden = (
            re.compile(r"^(?:blacklist|install|alias)\s+nvidia"),
            re.compile(r"^alias\s+char-major-195\b"),
        )
        lines = _non_comment_lines((DEB_DIR / "nvdriver.conf").read_text(encoding="utf-8"))
        for line in lines:
            for pattern in forbidden:
                self.assertNotRegex(line, pattern)
            self.assertNotIn("uvm_sysfs_compat=1", line)
        self.assertEqual(lines, ["options nvidia_rs runtime_engines=1 pci_target=*"])

        # Guard regexes must catch sibling modules and alias redirects without rejecting softdep.
        for bad in (
            "blacklist nvidia_uvm",
            "install nvidia_drm /bin/false",
            "alias nvidia nvidia_rs",
            "alias char-major-195-* nvidia_rs",
        ):
            self.assertTrue(any(p.search(bad) for p in forbidden), f"guard missed {bad!r}")
        self.assertFalse(any(p.search("softdep nvidia_rs pre: video") for p in forbidden))

    def test_copyright_contains_mit_license(self) -> None:
        text = (DEB_DIR / "copyright").read_text(encoding="utf-8")
        self.assertIn("License: LicenseRef-MITNC-1.1", text)
        self.assertIn("permission is hereby granted, free of charge", text)


if __name__ == "__main__":
    unittest.main()
