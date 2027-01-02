"""Offline regression tests for the bootstrap installer's release-age policy."""

import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import subprocess
import tempfile
import termios
import unittest

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = (ROOT / "packaging/standalone/install.envsubst").read_text().split(
    "\ninstall_mise\n", 1
)[0]


class ReleaseAgeTests(unittest.TestCase):
    def run_shell(self, command, **variables):
        env = {k: v for k, v in os.environ.items() if not k.startswith("MISE_")}
        env.update(variables)
        return subprocess.run(
            ["sh", "-c", SCRIPT + "\n" + command],
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )

    def resolve(self, **variables):
        return self.run_shell(
            """
            date() { echo 1000000; }
            curl() { printf 'v2026.10.0 999999\nv2026.9.30 913600\nv2026.9.29 300000\n'; }
            resolve_release
            """,
            **variables,
        )

    def test_default_and_boundary(self):
        result = self.resolve()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "2026.9.30")

    def test_global_setting(self):
        self.assertEqual(
            self.resolve(MISE_MINIMUM_RELEASE_AGE="7d").stdout.strip(), "2026.9.29"
        )

    def test_override_and_zero(self):
        result = self.resolve(
            MISE_MINIMUM_RELEASE_AGE="7d", MISE_SELF_UPDATE_MINIMUM_RELEASE_AGE="0s"
        )
        self.assertEqual(result.stdout.strip(), "2026.10.0")

    def test_pin_bypasses_policy_and_network(self):
        result = self.run_shell(
            "curl() { exit 77; }; resolve_release",
            MISE_VERSION="v2026.10.0",
            MISE_SELF_UPDATE_MINIMUM_RELEASE_AGE="invalid",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "2026.10.0")

    def test_invalid_age(self):
        for age in ["", "-1d", "garbage", "1mo", "1.5d"]:
            with self.subTest(age=age):
                self.assertNotEqual(
                    self.resolve(MISE_SELF_UPDATE_MINIMUM_RELEASE_AGE=age).returncode, 0
                )

    def test_units(self):
        for age in ["86400s", "1440m", "24h", "1d"]:
            with self.subTest(age=age):
                self.assertEqual(
                    self.resolve(MISE_SELF_UPDATE_MINIMUM_RELEASE_AGE=age).stdout.strip(),
                    "2026.9.30",
                )
        self.assertEqual(
            self.resolve(MISE_SELF_UPDATE_MINIMUM_RELEASE_AGE="1w").stdout.strip(),
            "2026.9.29",
        )

    def test_no_eligible_release(self):
        self.assertNotEqual(self.resolve(MISE_MINIMUM_RELEASE_AGE="90d").returncode, 0)

    def test_failed_fetch(self):
        result = self.run_shell("curl() { return 1; }; resolve_release")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not fetch", result.stderr)

    def test_invalid_index(self):
        for index in ["", "v2026.1.0", "latest 1", "v2026.1.0 1 extra", "v2026.1.0 1\nv2026.2.0 unknown"]:
            with self.subTest(index=index):
                result = self.run_shell('printf "%s\\n" "$INDEX" | select_release 1000', INDEX=index)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_mise_order_not_publication_order(self):
        result = self.run_shell(
            "printf 'v2026.9.30 500\nv2026.10.0 200\nv2026.9.29 800\n' | select_release 1000"
        )
        self.assertEqual(result.stdout.strip(), "2026.10.0")

    def publish_index(self, releases):
        script = (ROOT / "scripts/publish-version.sh").read_text()
        jq_filter = script.split("jq -sr '", 1)[1].split("' >", 1)[0]
        return subprocess.run(
            ["jq", "-sr", jq_filter], input=releases, text=True,
            capture_output=True, check=False,
        )

    def test_publication_index_uses_published_time_and_all_pages(self):
        def release(tag, **kwargs):
            return dict(tag_name=tag, draft=False, prerelease=False,
                        created_at="2000-01-01T00:00:00Z",
                        published_at="2026-01-01T00:00:00Z", **kwargs)
        newest = release("v2026.10.0")
        draft = dict(release("v9999.1.0"), draft=True)
        prerelease = dict(release("v9999.2.0"), prerelease=True)
        result = self.publish_index(
            json.dumps([release("v2026.9.30"), draft, prerelease]) + "\n" +
            json.dumps([newest])
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "v2026.10.0\t1767225600\nv2026.9.30\t1767225600\n")

    def test_publication_index_requires_publication_time(self):
        result = self.publish_index(json.dumps([dict(
            tag_name="v2026.1.0", draft=False, prerelease=False,
            created_at="2000-01-01T00:00:00Z", published_at=None,
        )]))
        self.assertNotEqual(result.returncode, 0)

    def test_existing_versions(self):
        for version, expected_status, downloads in [
            ("2026.10.0", 0, False),
            ("2026.10.0-DEBUG", 0, False),
            ("2026.9.29-DEBUG", 1, True),
            ("", 1, False),
        ]:
            with self.subTest(version=version), tempfile.TemporaryDirectory() as tmp:
                binary = Path(tmp) / "mise"
                binary.write_text(f"#!/bin/sh\necho {version}\n")
                binary.chmod(0o755)
                result = self.run_shell(
                    """
                    resolve_release() { echo 2026.9.30; }
                    download_file() { echo DOWNLOAD_ATTEMPTED >&2; return 1; }
                    install_mise
                    """,
                    MISE_INSTALL_PATH=str(binary),
                    MISE_INSTALL_OS="linux",
                    MISE_INSTALL_ARCH="x64",
                    MISE_INSTALL_EXT="tar.gz",
                    MISE_CURRENT_VERSION="v2026.10.0",
                )
                self.assertEqual(result.returncode, expected_status, result.stderr)
                self.assertEqual("DOWNLOAD_ATTEMPTED" in result.stderr, downloads, result.stderr)
                if expected_status == 0:
                    self.assertIn("keeping installed version", result.stderr)

    def test_release_publication_promotes_installer_after_index(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "aws.log"
            env = os.environ.copy()
            env.update(CLOUDFLARE_ACCESS_KEY_ID="test", CLOUDFLARE_SECRET_ACCESS_KEY="test",
                       CLOUDFLARE_API_TOKEN="test", GITHUB_REPOSITORY="jdx/mise", TEST_AWS_LOG=str(log))
            result = subprocess.run(
                ["bash", "-c", r'''
                    aws() { echo "$*" >>"$TEST_AWS_LOG"; }
                    curl() { :; }
                    gh() { if [[ $2 == */latest ]]; then echo v2026.1.0; return; fi; echo '[{"tag_name":"v2026.1.0","draft":false,"prerelease":false,"published_at":"2026-01-01T00:00:00Z"}]'; }
                    export -f aws curl gh
                    bash "$1" v2026.1.0
                ''', "test", str(ROOT / "scripts/publish-version.sh")],
                env=env, text=True, capture_output=True, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            calls = log.read_text().splitlines()
            index = next(i for i, call in enumerate(calls) if "s3://mise/releases.tsv" in call)
            installer = next(i for i, call in enumerate(calls) if "s3://mise/install.sh " in call)
            self.assertLess(index, installer)
            self.assertIn("s3://mise/v2026.1.0/install.sh", calls[installer])

    def publish_with_staged_keys(self, staged, missing="", latest="v2026.1.0"):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "aws.log"
            env = os.environ.copy()
            env.update(CLOUDFLARE_ACCESS_KEY_ID="test", CLOUDFLARE_SECRET_ACCESS_KEY="test",
                       CLOUDFLARE_API_TOKEN="test", GITHUB_REPOSITORY="jdx/mise",
                       TEST_AWS_LOG=str(log), TEST_STAGED=staged, TEST_MISSING=missing, TEST_LATEST=latest)
            result = subprocess.run(
                ["bash", "-c", r'''
                    aws() { echo "$*" >>"$TEST_AWS_LOG"; case "$*" in *"head-object"*"--key $TEST_MISSING") [ -n "$TEST_MISSING" ] && return 254;; *list-objects-v2*) printf '%b\n' "$TEST_STAGED";; esac; }
                    curl() { :; }
                    gh() { if [[ $2 == */latest ]]; then echo "$TEST_LATEST"; return; fi; echo '[{"tag_name":"v2026.1.0","draft":false,"prerelease":false,"published_at":"2026-01-01T00:00:00Z"}]'; }
                    export -f aws curl gh
                    bash "$1" v2026.1.0
                ''', "test", str(ROOT / "scripts/publish-version.sh")],
                env=env, text=True, capture_output=True, check=False,
            )
            return result, log.read_text()

    def test_stale_publication_stops_before_any_live_write(self):
        result, calls = self.publish_with_staged_keys("v2026.1.0/promotion.json", latest="v2026.1.1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Refusing to promote", result.stderr)
        self.assertNotIn("s3 cp", calls)
        self.assertNotIn("promotion.json", calls)

    def test_release_without_powershell_installer_still_publishes(self):
        result, calls = self.publish_with_staged_keys("None")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("install.ps1", calls.replace("--prefix v2026.1.0/install.ps1", ""))

    def test_release_with_powershell_installer_promotes_it(self):
        staged = "v2026.1.0/install.ps1\\tv2026.1.0/install.ps1.sig\\tv2026.1.0/install.ps1.minisig"
        result, calls = self.publish_with_staged_keys(staged.replace("\\t", "\n"))
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in ("install.ps1", "install.ps1.sig", "install.ps1.minisig"):
            self.assertIn(f"head-object --bucket mise --key v2026.1.0/{name}", calls)
            self.assertIn(f"cp s3://mise/v2026.1.0/{name} s3://mise/{name} ", calls)

    def test_staged_powershell_installer_requires_both_signatures(self):
        staged = "v2026.1.0/install.ps1\nv2026.1.0/install.ps1.sig\nv2026.1.0/install.ps1.minisig"
        for name in ("install.ps1.sig", "install.ps1.minisig"):
            result, calls = self.publish_with_staged_keys(staged, f"v2026.1.0/{name}")
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("s3 cp", calls)

    def test_paginated_retry_discards_partial_response_and_waits_for_reset(self):
        helper = ROOT / "scripts/gh-api-retry.sh"
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                ["bash", "-c", r'''
                    set -euo pipefail
                    source "$1"
                    gh() {
                        if [[ $2 == rate_limit ]]; then echo "0 110"; return; fi
                        if [[ ! -f "$2" ]]; then
                            touch "$2"
                            echo "partial page that must be discarded"
                            return 1
                        fi
                        echo "complete pages"
                    }
                    date() { echo 100; }
                    sleep() { echo "sleep $1" >&2; }
                    gh_api "$2" --paginate
                ''', "test", str(helper), str(Path(tmp) / "attempt")],
                text=True, capture_output=True, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "complete pages")
            self.assertIn("sleep 15", result.stderr)


class LibcDetectionTests(unittest.TestCase):
    """get_arch must detect musl without probing a missing /bin/ls."""

    def get_arch(self, ldd_musl=False, ldd_ls_musl=False, ldd_ls_missing=False, **variables):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "ldd.log"
            log.touch()
            ldd = Path(tmp) / "ldd"
            ldd.write_text(
                "#!/bin/sh\n"
                'echo "$1" >>"$LDD_LOG"\n'
                'if [ "${LDD_LS_MISSING-}" = 1 ]; then\n'
                '  case "$1" in /bin/ls|/usr/bin/ls)\n'
                '    echo "ldd: $1: No such file or directory" >&2\n'
                "    exit 1\n"
                "  ;; esac\n"
                "fi\n"
                'if [ "${LDD_LS_MUSL-}" = 1 ]; then\n'
                '  case "$1" in /bin/ls|/usr/bin/ls)\n'
                "    echo '	/lib/ld-musl-x86_64.so.1 (0x1)'\n"
                "    exit 0\n"
                "  ;; esac\n"
                "fi\n"
                'if [ "${LDD_MUSL-}" = 1 ]; then\n'
                "  echo '	/lib/ld-musl-x86_64.so.1 (0x1)'\n"
                "else\n"
                "  echo '	libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x1)'\n"
                "fi\n"
            )
            ldd.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if not k.startswith("MISE_")}
            env.update(
                PATH=f"{tmp}:{env.get('PATH', '')}",
                LDD_LOG=str(log),
                LDD_MUSL="1" if ldd_musl else "0",
                LDD_LS_MUSL="1" if ldd_ls_musl else "0",
                LDD_LS_MISSING="1" if ldd_ls_missing else "0",
            )
            env.update(variables)
            result = subprocess.run(
                [
                    "sh",
                    "-c",
                    SCRIPT
                    + """
                    uname() {
                      case "$1" in
                        -m) echo x86_64 ;;
                        -o) echo "${UNAME_O:-GNU/Linux}" ;;
                        *) command uname "$@" ;;
                      esac
                    }
                    get_arch
                    """,
                ],
                env=env,
                text=True,
                capture_output=True,
                check=False,
            )
            return result, log.read_text().splitlines()

    def test_glibc_probe_does_not_print_missing_bin_ls(self):
        result, probed = self.get_arch(ldd_ls_missing=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "x64")
        self.assertTrue(probed)
        self.assertNotIn("No such file or directory", result.stderr)
        self.assertEqual(result.stderr, "")

    def test_musl_probe_selects_musl_build(self):
        result, probed = self.get_arch(ldd_musl=True, ldd_ls_missing=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "x64-musl")
        self.assertTrue(probed)
        self.assertNotIn("No such file or directory", result.stderr)

    def test_later_musl_candidate_selects_musl_build(self):
        if not os.access("/bin/ls", os.X_OK) and not os.access("/usr/bin/ls", os.X_OK):
            self.skipTest("no ls candidate to probe after /bin/sh")
        result, probed = self.get_arch(ldd_ls_musl=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "x64-musl")
        self.assertTrue(any(path.endswith("/ls") for path in probed), probed)
        self.assertEqual(result.stderr, "")

    def test_install_musl_override_skips_probe(self):
        result, probed = self.get_arch(MISE_INSTALL_MUSL="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "x64-musl")
        self.assertEqual(probed, [])

    def test_android_selects_musl_without_probe(self):
        result, probed = self.get_arch(UNAME_O="Android")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "x64-musl")
        self.assertEqual(probed, [])


MIRROR = "https://mise.jdx.dev"
GITHUB = "https://github.com/jdx/mise/releases/download"


class DownloadSourceTests(unittest.TestCase):
    """Runs install_mise offline against a fake curl that serves a real tarball.

    mise.jdx.dev URLs serve MIRROR_TARBALL and MIRROR_SUM, which differ from the
    genuine GitHub ones when a test simulates a compromised mirror.
    """

    CURL_STUB = r"""
        curl() {
            eval "u=\${$#}"
            echo "$u" >>"$CURL_LOG"
            case " $FAIL_URLS " in *" $u "*) return 22 ;; esac
            # fail the first two requests, like GitHub's transient status 618
            case " $FLAKY_URLS " in *" $u "*)
                [ "$(grep -cxF "$u" "$CURL_LOG")" -gt 2 ] || return 22 ;;
            esac
            case " $OTHER_ASSET_SUM_URLS " in *" $u "*)
                printf '%064d  ./mise-v0-macos-arm64.tar.gz\n' 0
                return ;;
            esac
            stub_tarball="$TARBALL" stub_sum="$SUM"
            case "$u" in https://mise.jdx.dev/*)
                stub_tarball="$MIRROR_TARBALL" stub_sum="$MIRROR_SUM" ;;
            esac
            case "$1" in
                -\#fLo) cp "$stub_tarball" "$2" ;;
                *) printf '%s  ./%s\n' "$stub_sum" "$(basename "$TARBALL")" ;;
            esac
        }
        sleep() { echo "sleep $1" >&2; }
        install_mise
    """

    @staticmethod
    def make_tarball(root, asset, output):
        binary = root / "mise/bin/mise"
        binary.parent.mkdir(parents=True)
        binary.write_text(f"#!/bin/sh\necho {output}\n")
        binary.chmod(0o755)
        tarball = root / asset
        subprocess.run(["tar", "-czf", str(tarball), "-C", str(root), "mise"], check=True)
        return tarball, hashlib.sha256(tarball.read_bytes()).hexdigest()

    def install(self, version="2026.1.0", fail_urls=(), flaky_urls=(), other_asset_sum_urls=(),
                tampered_mirror=False, broken_archive=False, existing=None, prelude="", **variables):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            asset = f"mise-v{version}-linux-x64.tar.gz"
            tarball, digest = self.make_tarball(tmp / "genuine", asset, version)
            if broken_archive:
                # its checksum is right, but it cannot be extracted
                tarball.write_bytes(tarball.read_bytes()[:40])
                digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
            if existing:
                binary = tmp / "bin/mise"
                binary.parent.mkdir()
                binary.write_text(f"#!/bin/sh\necho {existing}\n")
                binary.chmod(0o755)
            mirror_tarball, mirror_digest = tarball, digest
            if tampered_mirror:
                # a self-consistent archive and checksum served by mise.jdx.dev
                mirror_tarball, mirror_digest = self.make_tarball(tmp / "tampered", asset, "evil")
            log = tmp / "curl.log"
            log.touch()
            env = {k: v for k, v in os.environ.items() if not k.startswith("MISE_")}
            env.update(
                CURL_LOG=str(log), TARBALL=str(tarball), SUM=digest,
                MIRROR_TARBALL=str(mirror_tarball), MIRROR_SUM=mirror_digest,
                FAIL_URLS=" ".join(u.format(v=version, a=asset) for u in fail_urls),
                FLAKY_URLS=" ".join(u.format(v=version, a=asset) for u in flaky_urls),
                # these serve a SHASUMS256.txt that only lists an unrelated asset
                OTHER_ASSET_SUM_URLS=" ".join(
                    u.format(v=version, a=asset) for u in other_asset_sum_urls
                ),
                MISE_INSTALL_PATH=str(tmp / "bin/mise"), MISE_INSTALL_OS="linux",
                MISE_INSTALL_ARCH="x64", MISE_INSTALL_EXT="tar.gz",
                MISE_CURRENT_VERSION="v2026.10.0", MISE_VERSION=version, MISE_INSTALL_HELP="0",
            )
            # static checksums baked into the rendered script for the built-in version
            for name in re.findall(r"\$(MISE_CHECKSUM_\w+)", SCRIPT):
                env[name] = f"{digest}  ./{asset}"
            env.update(variables)
            result = subprocess.run(
                ["sh", "-c", SCRIPT + "\n" + prelude + self.CURL_STUB],
                env=env, text=True, capture_output=True, check=False,
            )
            installed = (tmp / "bin/mise").exists()
            # everything in the install directory, by name
            self.files = {
                f.name: (f.read_text(), f.stat().st_mode & 0o777) for f in (tmp / "bin").glob("*")
            } | {f.name: None for f in (tmp / "bin").glob(".*")}
            return result, log.read_text().splitlines(), installed

    def assert_installed(self, result, installed):
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(installed, result.stderr)

    def test_pinned_version_uses_mirror_verified_against_github(self):
        result, urls, installed = self.install()
        self.assert_installed(result, installed)
        self.assertEqual(urls, [
            f"{MIRROR}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz",
            f"{GITHUB}/v2026.1.0/SHASUMS256.txt",
        ])

    def test_pinned_version_falls_back_to_github(self):
        result, urls, installed = self.install(fail_urls=[MIRROR + "/v{v}/{a}"])
        self.assert_installed(result, installed)
        self.assertIn("trying GitHub Releases", result.stderr)
        self.assertEqual(urls, [
            f"{MIRROR}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz",
            f"{GITHUB}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz",
            f"{GITHUB}/v2026.1.0/SHASUMS256.txt",
        ])

    def assert_refused(self, result, installed, message):
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertFalse(installed, result.stderr)
        self.assertIn(message, result.stderr)

    def test_tampered_mirror_archive_fails(self):
        # mise.jdx.dev's own SHASUMS256.txt would match its archive, but only
        # GitHub's is consulted
        result, urls, installed = self.install(tampered_mirror=True)
        self.assert_refused(result, installed, "checksum mismatch")
        self.assertNotIn(f"{MIRROR}/v2026.1.0/SHASUMS256.txt", urls)

        # the built-in version is checked against the checksums embedded in the script
        result, urls, installed = self.install(version="2026.10.0", tampered_mirror=True)
        self.assert_refused(result, installed, "checksum mismatch")
        self.assertEqual(urls, [f"{MIRROR}/v2026.10.0/mise-v2026.10.0-linux-x64.tar.gz"])

    def test_no_github_checksum_fails_without_mirror_fallback(self):
        github_sums = GITHUB + "/v{v}/SHASUMS256.txt"
        for case, kwargs, sum_requests in [
            ("download fails", dict(fail_urls=[github_sums]), 4),
            ("asset not listed", dict(other_asset_sum_urls=[github_sums]), 1),
        ]:
            with self.subTest(case=case):
                result, urls, installed = self.install(**kwargs)
                self.assert_refused(result, installed, "no checksum found")
                self.assertEqual(urls, [
                    f"{MIRROR}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz",
                ] + [f"{GITHUB}/v2026.1.0/SHASUMS256.txt"] * sum_requests)

    def test_builtin_version_without_static_checksum_fails(self):
        empty = {name: "" for name in re.findall(r"\$(MISE_CHECKSUM_\w+)", SCRIPT)}
        result, urls, installed = self.install(version="2026.10.0", **empty)
        self.assert_refused(result, installed, "no checksum found")

    def test_checksum_mismatch_fails(self):
        result, urls, installed = self.install(SUM="0" * 64)
        self.assert_refused(result, installed, "checksum mismatch")

    def test_existing_mise_is_replaced(self):
        result, urls, installed = self.install(existing="2025.1.0")
        self.assert_installed(result, installed)
        self.assertEqual(self.files, {"mise": ("#!/bin/sh\necho 2026.1.0\n", 0o755)})

    def test_failed_install_keeps_existing_mise(self):
        for case, kwargs in [
            ("download fails", dict(fail_urls=[MIRROR + "/v{v}/{a}", GITHUB + "/v{v}/{a}"])),
            ("wrong checksum", dict(SUM="0" * 64)),
            ("broken archive", dict(broken_archive=True)),
            # as on a full disk: the copy stops halfway
            ("copy fails", dict(prelude='mv() { for to; do :; done; echo partial >"$to"; return 1; }')),
            ("rename fails", dict(
                prelude='mv() { case "$3" in */mise) return 1 ;; *) command mv "$@" ;; esac; }')),
        ]:
            with self.subTest(case=case):
                result, urls, installed = self.install(existing="2025.1.0", **kwargs)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(
                    self.files, {"mise": ("#!/bin/sh\necho 2025.1.0\n", 0o755)}, result.stderr)

    def test_both_hosts_fail(self):
        result, urls, installed = self.install(
            fail_urls=[MIRROR + "/v{v}/{a}", GITHUB + "/v{v}/{a}"]
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(installed)
        self.assertIn(f"failed to download {GITHUB}/v2026.1.0/", result.stderr)
        # the mirror is tried once, GitHub four times with backoff
        self.assertEqual(urls, [f"{MIRROR}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz"]
                         + [f"{GITHUB}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz"] * 4)
        self.assertEqual(re.findall(r"^sleep (\d+)$", result.stderr, re.M), ["1", "2", "4"])

    def test_transient_github_failures_are_retried(self):
        github_sums = GITHUB + "/v{v}/SHASUMS256.txt"
        github_asset = GITHUB + "/v{v}/{a}"
        result, urls, installed = self.install(flaky_urls=[github_sums])
        self.assert_installed(result, installed)
        self.assertEqual(urls, [
            f"{MIRROR}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz",
        ] + [f"{GITHUB}/v2026.1.0/SHASUMS256.txt"] * 3)
        self.assertIn("retrying in 1s", result.stderr)

        result, urls, installed = self.install(
            MISE_INSTALL_FROM_GITHUB="1", flaky_urls=[github_asset, github_sums]
        )
        self.assert_installed(result, installed)
        self.assertEqual(urls, [f"{GITHUB}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz"] * 3
                         + [f"{GITHUB}/v2026.1.0/SHASUMS256.txt"] * 3)

    def test_failed_attempt_output_is_discarded(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = self.fetch_with_partial_failure(Path(tmp) / "attempted")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "complete\n")

    @staticmethod
    def fetch_with_partial_failure(attempted):
        return subprocess.run(
            ["sh", "-c", SCRIPT + r"""
                curl() {
                    if [ ! -f "$ATTEMPTED" ]; then
                        touch "$ATTEMPTED"
                        printf 'partial'
                        return 18
                    fi
                    printf 'complete
'
                }
                sleep() { :; }
                fetch_text https://github.com/jdx/mise/releases/download/v1/SHASUMS256.txt
            """],
            env={**{k: v for k, v in os.environ.items() if not k.startswith("MISE_")},
                 "ATTEMPTED": str(attempted)},
            text=True, capture_output=True, check=False,
        )

    def test_install_from_github(self):
        for value in ["1", "true"]:
            with self.subTest(value=value):
                result, urls, installed = self.install(MISE_INSTALL_FROM_GITHUB=value)
                self.assert_installed(result, installed)
                self.assertEqual(urls, [
                    f"{GITHUB}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz",
                    f"{GITHUB}/v2026.1.0/SHASUMS256.txt",
                ])

    def test_builtin_version_uses_static_checksum_and_falls_back(self):
        result, urls, installed = self.install(version="2026.10.0")
        self.assert_installed(result, installed)
        self.assertEqual(urls, [f"{MIRROR}/v2026.10.0/mise-v2026.10.0-linux-x64.tar.gz"])

        result, urls, installed = self.install(version="2026.10.0", fail_urls=[MIRROR + "/v{v}/{a}"])
        self.assert_installed(result, installed)
        self.assertEqual(urls, [
            f"{MIRROR}/v2026.10.0/mise-v2026.10.0-linux-x64.tar.gz",
            f"{GITHUB}/v2026.10.0/mise-v2026.10.0-linux-x64.tar.gz",
        ])

    def test_tarball_url_override_has_no_fallback(self):
        custom = "https://example.invalid/mise-v2026.10.0-linux-x64.tar.gz"
        result, urls, installed = self.install(version="2026.10.0", MISE_TARBALL_URL=custom)
        self.assert_installed(result, installed)
        self.assertEqual(urls, [custom])

        result, urls, installed = self.install(
            version="2026.10.0", MISE_TARBALL_URL=custom, fail_urls=[custom]
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(urls, [custom])

        # the override only applies to the built-in version, as before
        result, urls, installed = self.install(MISE_TARBALL_URL=custom)
        self.assert_installed(result, installed)
        self.assertEqual(urls[0], f"{MIRROR}/v2026.1.0/mise-v2026.1.0-linux-x64.tar.gz")


class RunAfterInstallTests(unittest.TestCase):
    """Runs the whole installer to see what it runs next. mise is already installed,
    or with `fresh` comes from a tarball that a fake curl serves."""

    INSTALLER = ROOT / "packaging/standalone/install.envsubst"

    def run_installer(self, *args, piped=True, stdin="", terminal=None, status=0,
                      shell="sh", fresh=False, prefix="", command=None, **variables):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(os.path.realpath(tmp))
            start = tmp / "start dir"
            start.mkdir()
            binary = tmp / "mise"
            binary.write_text(
                "#!/bin/sh\n"
                'if [ "$1" = version ]; then echo 9999.1.0; exit; fi\n'
                "pwd\n"
                'for arg in "$@"; do echo "arg=$arg"; done\n'
                'read -r line || true; echo "stdin=$line"\n'
                f"exit {status}\n"
            )
            curl = tmp / "curl"
            curl.write_text("#!/bin/sh\nprintf 'v2026.1.0\\t1\\n'\n")
            for file in (binary, curl):
                file.chmod(0o755)
            if fresh:
                (tmp / "genuine/mise/bin").mkdir(parents=True)
                binary.rename(tmp / "genuine/mise/bin/mise")
                tarball = tmp / "mise-v2026.1.0-linux-x64.tar.gz"
                subprocess.run(
                    ["tar", "-czf", str(tarball), "-C", str(tmp / "genuine"), "mise"], check=True
                )
                digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
                curl.write_text(
                    "#!/bin/sh\n"
                    f'case "$1" in -\\#fLo) cp "{tarball}" "$2" ;;\n'
                    f"*) echo '{digest}  ./{tarball.name}' ;; esac\n"
                )
                variables.update(MISE_VERSION="2026.1.0", MISE_INSTALL_OS="linux",
                                 MISE_INSTALL_ARCH="x64", MISE_INSTALL_EXT="tar.gz")
            env = {k: v for k, v in os.environ.items() if not k.startswith("MISE_")}
            env.update(PATH=f"{tmp}:{env['PATH']}", MISE_INSTALL_PATH=str(binary),
                       MISE_CURRENT_VERSION="v2026.2.0", SHELL="/bin/zsh")
            env.update(variables)
            if command is None:
                command = [shell] if prefix else [shell, "-s", "--"]
                if not piped:
                    command = [shell, str(self.INSTALLER)]
            leader, follower = pty.openpty()
            try:
                if terminal is not None:
                    # no echo: macOS keeps an exiting process until someone reads it
                    modes = termios.tcgetattr(follower)
                    modes[3] &= ~termios.ECHO
                    termios.tcsetattr(follower, termios.TCSANOW, modes)
                    os.write(leader, terminal.encode())

                def take_terminal():
                    if terminal is not None:
                        fcntl.ioctl(follower, termios.TIOCSCTTY, 0)

                result = subprocess.run(
                    [*command, *args],
                    input=prefix + self.INSTALLER.read_text() if piped else stdin,
                    cwd=start, env=env, text=True, capture_output=True, check=False,
                    start_new_session=True, preexec_fn=take_terminal, pass_fds=[follower],
                    timeout=30,
                )
            finally:
                os.close(leader)
                os.close(follower)
            return result, result.stdout.replace(str(start), "START").splitlines()

    def test_without_arguments_prints_the_hint(self):
        result, output = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(output, [])
        self.assertIn("activate zsh", result.stderr)

    def test_arguments_run_mise_from_the_starting_directory(self):
        result, output = self.run_installer("use", "-g", "a b", "*")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(output, ["START", "arg=use", "arg=-g", "arg=a b", "arg=*", "stdin="])
        self.assertNotIn("activate zsh", result.stderr)

    def test_fresh_install_runs_mise_from_the_starting_directory(self):
        result, output = self.run_installer("bootstrap", fresh=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("installed successfully", result.stderr)
        self.assertEqual(output, ["START", "arg=bootstrap", "stdin="])

    def test_piped_script_gives_mise_the_terminal(self):
        # with a path, `$0` names a file although the script comes from the pipe
        for shell in ("sh", "/bin/sh", "/bin/bash"):
            with self.subTest(shell=shell):
                result, output = self.run_installer("bootstrap", terminal="answer\n", shell=shell)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(output[-1], "stdin=answer")
                # mise.run/gh puts the arguments in the script, so there is no `-s`
                result, output = self.run_installer(
                    terminal="answer\n", shell=shell, prefix="set -- bootstrap\n"
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(output[-2:], ["arg=bootstrap", "stdin=answer"])

    def test_script_file_keeps_stdin(self):
        result, output = self.run_installer(
            "bootstrap", piped=False, stdin="piped\n", terminal="answer\n"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(output[-1], "stdin=piped")

    def test_script_as_a_command_string_does_not_read_stdin(self):
        # `sh -c "$(curl ...)" -- bootstrap` makes `$0` "--", for which grep would
        # read stdin, and here find what it looks for
        for name in ("--", "sh"):
            result, output = self.run_installer(
                "bootstrap", piped=False, stdin="run_mise() {\n", terminal="answer\n",
                command=["sh", "-c", self.INSTALLER.read_text(), name],
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(output[-2:], ["arg=bootstrap", "stdin=answer"])

    def test_deleted_directory_does_not_stop_an_install_without_arguments(self):
        for shell in ("sh", "bash"):
            result, _ = self.run_installer(
                piped=False,
                command=[shell, "-c", f'rmdir "$PWD" && exec {shell} "$0"', str(self.INSTALLER)],
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_exit_status_is_that_of_mise(self):
        self.assertEqual(self.run_installer("bootstrap", status=7)[0].returncode, 7)

    def test_failed_install_does_not_run_mise(self):
        result, output = self.run_installer("bootstrap", MISE_MINIMUM_RELEASE_AGE="invalid")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(output, [])


if __name__ == "__main__":
    unittest.main()
