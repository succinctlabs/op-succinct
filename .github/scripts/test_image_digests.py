import base64
import unittest
from io import BytesIO
from unittest.mock import patch
from urllib.error import HTTPError

import image_digests as digests

TAG = "v5.0.0"
SHA = "a" * 40


class PublicationTests(unittest.TestCase):
    def setUp(self):
        self.release = {"id": 12, "draft": False, "assets": []}
        self.runs = [
            {
                "path": f".github/workflows/{name}.yml",
                "head_branch": TAG,
                "head_sha": SHA,
                "event": "push",
                "conclusion": "success",
            }
            for name in ("docker-build", "docker-build-lite")
        ]
        for name in ("github", "build_manifest", "upload"):
            mocked = patch.object(digests, name)
            self.addCleanup(mocked.stop)
            setattr(self, name, mocked.start())
        self.github.side_effect = self.read_api
        self.build_manifest.return_value = b"manifest"

    def read_api(self, path):
        if path == f"releases/tags/{TAG}":
            return self.release
        if path.startswith("commits/refs/tags/"):
            return {"sha": SHA}
        if path.startswith("actions/runs?"):
            return {"workflow_runs": self.runs}
        self.fail(path)

    def test_supported_release_tags(self):
        self.github.side_effect = None
        self.github.return_value = {"draft": True}
        for tag in ("v3.17.0", "v4.11.0", "v5.0.0-rc.1"):
            with self.subTest(tag=tag):
                digests.publish(tag)
                self.github.assert_called_with(f"releases/tags/{tag}")

    def test_rejects_unsupported_release_tags(self):
        for tag in ("v2.9.0", "v6.0.0", "v5.0", "v5.0.0-rc", "v5.0.0-beta.1"):
            with self.subTest(tag=tag), self.assertRaisesRegex(ValueError, "Unsupported"):
                digests.publish(tag)
        self.github.assert_not_called()

    def test_release_before_last_build(self):
        self.runs[0]["conclusion"] = None
        digests.publish(TAG)
        self.build_manifest.assert_not_called()
        self.runs[0]["conclusion"] = "success"
        digests.publish(TAG)
        self.upload.assert_called_once_with(12, b"manifest")

    def test_release_after_last_build(self):
        self.release["draft"] = True
        digests.publish(TAG)
        self.build_manifest.assert_not_called()
        self.release["draft"] = False
        digests.publish(TAG)
        self.upload.assert_called_once_with(12, b"manifest")

    def test_only_a_missing_release_can_defer_on_http_error(self):
        self.github.side_effect = HTTPError("", 404, "not found", {}, None)
        digests.publish(TAG)
        self.github.side_effect = HTTPError("", 403, "denied", {}, None)
        with self.assertRaises(HTTPError):
            digests.publish(TAG)
        self.upload.assert_not_called()

    def test_manual_run_reports_missing_prerequisites(self):
        self.runs.pop()
        with self.assertRaisesRegex(ValueError, "docker-build-lite"):
            digests.publish(TAG, manual=True)
        self.upload.assert_not_called()

    def test_tag_moved_during_verification(self):
        self.github.side_effect = [
            self.release,
            {"sha": SHA},
            {"workflow_runs": self.runs},
            {"sha": "b" * 40},
        ]
        with self.assertRaisesRegex(ValueError, "moved"):
            digests.publish(TAG)
        self.upload.assert_not_called()

    def test_wrong_runs_do_not_count(self):
        for field, value in (
            ("head_branch", "main"),
            ("head_sha", "b" * 40),
            ("event", "pull_request"),
            ("conclusion", "failure"),
        ):
            with self.subTest(field=field), patch.dict(self.runs[1], {field: value}):
                digests.publish(TAG)
        self.build_manifest.assert_not_called()
        self.upload.assert_not_called()

    def test_existing_asset_is_never_overwritten(self):
        asset = {"name": "image-digests.json", "digest": digests.sha256(b"manifest")}
        self.release["assets"] = [asset]
        digests.publish(TAG)
        asset["digest"] = digests.sha256(b"different")
        with self.assertRaises(ValueError):
            digests.publish(TAG)
        self.upload.assert_not_called()


class UploadTests(unittest.TestCase):
    @patch.dict("os.environ", GH_TOKEN="test-token")
    @patch("image_digests.urlopen")
    def test_fails_on_wrong_uploaded_digest(self, urlopen):
        urlopen.return_value = BytesIO(b'{"digest":"sha256:wrong"}')
        with self.assertRaisesRegex(ValueError, "digest"):
            digests.upload(12, b"manifest")
        request = urlopen.call_args.args[0]
        self.assertEqual(request.get_method(), "POST")
        self.assertEqual(request.data, b"manifest")
        self.assertEqual(
            request.full_url,
            "https://uploads.github.com/repos/succinctlabs/op-succinct/releases/12/assets?name=image-digests.json",
        )


class ImageTests(unittest.TestCase):
    @patch("image_digests.github")
    def test_uses_the_tagged_image_order_including_retired_images(self, github):
        def workflow(*names):
            text = "".join("  images: ghcr.io/${{ github.repository }}/" + n + "\n" for n in names)
            return {"content": base64.b64encode(text.encode()).decode()}

        validity = [
            "op-succinct",
            "op-succinct-altda",
            "op-succinct-agglayer",
            "op-succinct-agglayer-altda",
        ]
        lite = ["lite-proposer", "lite-challenger"]
        for extra in ([], ["retired-image"]):
            github.side_effect = [workflow(*validity, *extra), workflow(*lite)]
            self.assertEqual(digests.release_images(SHA), validity + extra + lite)
            self.assertEqual(
                [c.args[0] for c in github.call_args_list[-2:]],
                [f"contents/{path}?ref={SHA}" for path in digests.WORKFLOWS],
            )

        for invalid, error in (
            ([], "Missing release images"),
            (lite + ["lite-proposer"], "duplicate image"),
            (lite + ["../other"], "Invalid"),
        ):
            github.side_effect = [workflow(*validity), workflow(*invalid)]
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, error):
                digests.release_images(SHA)

    def test_platforms_and_labels(self):
        name = "op-succinct-agglayer"
        config = {
            "architecture": "amd64",
            "os": "linux",
            "config": {
                "Labels": {
                    "org.opencontainers.image.version": TAG,
                    "org.opencontainers.image.revision": SHA,
                }
            },
        }
        index = {
            "manifests": [
                {"platform": {"os": "linux", "architecture": "amd64"}, "digest": "manifest"}
            ]
        }
        objects = {"manifest": {"config": {"digest": "config"}}, "config": config}

        def get(kind, ref):
            if ref.startswith("v"):
                return index, "index"
            return objects[ref], ref

        with self.assertRaisesRegex(ValueError, "label"):
            digests.inspect_image("lite-proposer", TAG, "b" * 40, get)

        labels = config["config"]["Labels"]
        labels["org.opencontainers.image.version"] = "v3.17.0"
        image = digests.inspect_image(name, "v3.17.0", SHA, get)
        self.assertEqual(len(image["platforms"]), 1)

        arm = {"platform": {"os": "linux", "architecture": "arm64"}, "digest": "arm"}
        objects["arm"] = {"config": {"digest": "arm-config"}}
        objects["arm-config"] = {**config, "architecture": "arm64"}
        both = index["manifests"] + [arm]
        for tag in ("v4.11.0", TAG, "v5.0.0-rc.1"):
            labels["org.opencontainers.image.version"] = tag
            for variant in (name, name + "-altda"):
                with self.subTest(tag=tag, image=variant):
                    with self.assertRaisesRegex(ValueError, "expected platforms"):
                        digests.inspect_image(variant, tag, SHA, get)
                    with patch.dict(index, manifests=both):
                        result = digests.inspect_image(variant, tag, SHA, get)
                        self.assertEqual(len(result["platforms"]), 2)

    def test_digest_and_provenance_must_match(self):
        with self.assertRaisesRegex(ValueError, "digest"):
            digests.check_digest(b"data", digests.sha256(b"other"))
        with self.assertRaisesRegex(ValueError, "provenance"):
            digests.arm64_provenance([], "sha256:abc", SHA, None)
