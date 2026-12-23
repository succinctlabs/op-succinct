"""Verify the GHCR images and publish their digests on the matching release."""

import base64
import hashlib
import json
import os
import re
from urllib.error import HTTPError
from urllib.request import Request, urlopen

REPO = "succinctlabs/op-succinct"
ASSET = "image-digests.json"
REQUIRED_IMAGES = {
    "op-succinct",
    "op-succinct-altda",
    "op-succinct-agglayer",
    "op-succinct-agglayer-altda",
    "lite-proposer",
    "lite-challenger",
}
WORKFLOWS = (".github/workflows/docker-build.yml", ".github/workflows/docker-build-lite.yml")
PROVENANCE = "https://slsa.dev/provenance/v1"
ACCEPT = (
    "application/vnd.oci.image.index.v1+json, "
    "application/vnd.oci.image.manifest.v1+json, "
    "application/vnd.docker.distribution.manifest.list.v2+json, "
    "application/vnd.docker.distribution.manifest.v2+json"
)


def sha256(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def check_digest(data, expected):
    actual = sha256(data)
    if actual != expected:
        raise ValueError(f"Expected digest {expected}, got {actual}")
    return actual


def github(path):
    request = Request(f"https://api.github.com/repos/{REPO}/{path}")
    request.add_unredirected_header("Authorization", "Bearer " + os.environ["GH_TOKEN"])
    with urlopen(request, timeout=30) as response:
        return json.load(response)


def upload(release_id, data):
    url = f"https://uploads.github.com/repos/{REPO}/releases/{release_id}/assets?name={ASSET}"
    request = Request(url, data=data, headers={"Content-Type": "application/json"})
    request.add_unredirected_header("Authorization", "Bearer " + os.environ["GH_TOKEN"])
    with urlopen(request, timeout=30) as response:
        asset = json.load(response)
    check_digest(data, asset["digest"])
    print(f"Uploaded {asset['browser_download_url']}")


def registry(name, tag):
    # Public pull tokens keep the GitHub release token out of registry requests.
    path = f"{REPO}/{name}"
    with urlopen(
        f"https://ghcr.io/token?service=ghcr.io&scope=repository:{path}:pull", timeout=30
    ) as response:
        token = json.load(response)["token"]

    def get(kind, ref):
        request = Request(f"https://ghcr.io/v2/{path}/{kind}/{ref}", headers={"Accept": ACCEPT})
        request.add_unredirected_header("Authorization", "Bearer " + token)
        with urlopen(request, timeout=30) as response:
            data = response.read()
            expected = response.headers["Docker-Content-Digest"] if ref == tag else ref
        return json.loads(data), check_digest(data, expected)

    return get


def arm64_provenance(manifests, subject, commit, get):
    # The push-by-digest Agglayer builds omit OCI labels on ARM64.
    for entry in manifests:
        if entry.get("annotations", {}).get("vnd.docker.reference.digest") != subject:
            continue
        attestation, _ = get("manifests", entry["digest"])
        for layer in attestation["layers"]:
            if layer.get("annotations", {}).get("in-toto.io/predicate-type") != PROVENANCE:
                continue
            doc, digest = get("blobs", layer["digest"])
            subjects = [s["digest"].get("sha256") for s in doc["subject"]]
            if (
                doc["predicateType"] != PROVENANCE
                or subject.removeprefix("sha256:") not in subjects
            ):
                continue
            params = doc["predicate"]["buildDefinition"]["externalParameters"]
            args = params["request"]["root"]["request"]["args"]
            if (
                args["vcs:revision"] == commit
                and args["vcs:source"] == f"https://github.com/{REPO}"
            ):
                return {"revision_source": "BuildKit SLSA provenance", "provenance_digest": digest}
    raise ValueError(f"Missing matching ARM64 provenance for {subject} at {commit}")


def inspect_image(name, tag, commit, get):
    index, digest = get("manifests", tag)
    expected = ["amd64"]
    if tag.startswith(("v4.", "v5.")) and name.startswith("op-succinct-agglayer"):
        expected.append("arm64")

    platforms = []
    for entry in index["manifests"]:
        platform = entry["platform"]
        if platform["os"] == "unknown":
            continue  # BuildKit attestation
        manifest, manifest_digest = get("manifests", entry["digest"])
        config, config_digest = get("blobs", manifest["config"]["digest"])
        arch = platform["architecture"]
        if platform["os"] != "linux" or config["os"] != "linux" or config["architecture"] != arch:
            raise ValueError(f"{name}: invalid platform {platform}")

        labels = config["config"].get("Labels") or {}
        revision = labels.get("org.opencontainers.image.revision")
        version = labels.get("org.opencontainers.image.version")
        evidence = {}
        if arch == "arm64" and arch in expected and revision is None and version is None:
            evidence = arm64_provenance(index["manifests"], manifest_digest, commit, get)
        elif revision != commit or version != tag:
            raise ValueError(f"{name}/{arch}: image labels do not match {tag} at {commit}")

        platforms.append(
            {
                "os": "linux",
                "architecture": arch,
                "variant": platform.get("variant"),
                "manifest_digest": manifest_digest,
                "config_digest": config_digest,
                "revision": commit,
                "version": tag,
                **evidence,
            }
        )

    actual = sorted(p["architecture"] for p in platforms)
    if actual != expected:
        raise ValueError(f"{name}: expected platforms {expected}, got {actual}")
    return {
        "repository": f"ghcr.io/{REPO}/{name}",
        "tag": tag,
        "digest": digest,
        "platforms": platforms,
    }


def release_images(commit):
    # This script runs on main for all release lines. Older tags built more images.
    # Read only literal image names, in manifest order, without running code from the tag.
    names = []
    prefix = "images: ghcr.io/${{ github.repository }}/"
    for workflow in WORKFLOWS:
        file = github(f"contents/{workflow}?ref={commit}")
        for line in base64.b64decode(file["content"]).decode().splitlines():
            line = line.strip()
            if not line.startswith("images:"):
                continue
            name = line.removeprefix(prefix)
            if not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", name) or name in names:
                raise ValueError(f"Invalid or duplicate image in {workflow} at {commit}: {line}")
            names.append(name)
    missing = REQUIRED_IMAGES.difference(names)
    if missing:
        raise ValueError(f"Missing release images at {commit}: {sorted(missing)}")
    return names


def build_manifest(tag, commit):
    images = []
    for name in release_images(commit):
        print(f"Checking {name}:{tag}", flush=True)
        images.append(inspect_image(name, tag, commit, registry(name, tag)))
    document = {"tag": tag, "commit": commit, "images": images}
    return (json.dumps(document, indent=2) + "\n").encode()


def publish(tag, *, manual=False):
    if not re.fullmatch(r"v[345]\.\d+\.\d+(-rc\.\d+)?", tag, re.ASCII):
        raise ValueError(f"Unsupported release tag {tag!r}")

    # Publication and the two tag builds can finish in any order.
    def pending(message):
        if manual:
            raise ValueError(message)
        print(message)

    try:
        release = github(f"releases/tags/{tag}")
    except HTTPError as error:
        if error.code != 404:
            raise
        return pending(f"No published release for {tag} yet")
    if release["draft"]:
        return pending(f"{tag} is still a draft")

    tag_path = f"commits/refs/tags/{tag}?per_page=1"
    commit = github(tag_path)["sha"]
    runs = github(f"actions/runs?event=push&branch={tag}&head_sha={commit}&per_page=100")
    completed = {
        run["path"]
        for run in runs["workflow_runs"]
        if run["head_sha"] == commit
        and run["head_branch"] == tag
        and run["event"] == "push"
        and run["conclusion"] == "success"
    }
    missing = set(WORKFLOWS) - completed
    if missing:
        return pending(f"No successful tag build yet for {tag}: {sorted(missing)}")

    data = build_manifest(tag, commit)
    for asset in release["assets"]:
        if asset["name"] == ASSET:
            check_digest(data, asset["digest"])
            print(f"{ASSET} already matches {tag}")
            return

    if github(tag_path)["sha"] != commit:
        raise ValueError(f"{tag} moved during verification")
    upload(release["id"], data)


if __name__ == "__main__":
    publish(os.environ["TAG"], manual=os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch")
