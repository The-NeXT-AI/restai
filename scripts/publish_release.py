#!/usr/bin/env python3
"""Publish verified assets through a draft; the only script that writes to GitHub."""
import argparse
import json
import os
from pathlib import Path
import re
import urllib.error
import urllib.parse
import urllib.request
from release import checked_version, verify_release


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise ValueError("refusing to redirect a GitHub token")


class GitHub:
    def __init__(self, repository, token):
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository):
            raise ValueError("invalid repository")
        self.base = f"https://api.github.com/repos/{repository}"
        self.token = token
        self.opener = urllib.request.build_opener(NoRedirect)

    def request(self, method, path, body=None, missing=False):
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(self.base + path, data=data, method=method, headers={
            "Authorization": f"Bearer {self.token}", "Accept": "application/vnd.github+json",
            "Content-Type": "application/json", "X-GitHub-Api-Version": "2022-11-28",
        })
        try:
            with self.opener.open(request, timeout=120) as response:
                return json.load(response) if response.status != 204 else None
        except urllib.error.HTTPError as error:
            if missing and error.code == 404:
                return None
            raise RuntimeError(f"GitHub {method} {path} failed: HTTP {error.code}") from None

    def upload(self, url, path):
        url = url.split("{", 1)[0]
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme != "https" or parsed.hostname != "uploads.github.com":
            raise ValueError("unexpected GitHub upload endpoint")
        url += "?" + urllib.parse.urlencode({"name": path.name})
        with path.open("rb") as source:
            request = urllib.request.Request(url, data=source, method="POST", headers={
                "Authorization": f"Bearer {self.token}", "Accept": "application/vnd.github+json",
                "Content-Type": "application/octet-stream", "Content-Length": str(path.stat().st_size),
                "X-GitHub-Api-Version": "2022-11-28",
            })
            try:
                with self.opener.open(request, timeout=600) as response:
                    return json.load(response)
            except urllib.error.HTTPError as error:
                raise RuntimeError(f"GitHub asset upload {path.name} failed: HTTP {error.code}") from None


def ensure_tag(api, tag, commit):
    encoded = urllib.parse.quote(tag, safe="")
    ref = api.request("GET", f"/git/ref/tags/{encoded}", missing=True)
    if ref is None:
        api.request("POST", "/git/refs", {"ref": f"refs/tags/{tag}", "sha": commit})
        ref = api.request("GET", f"/git/ref/tags/{encoded}")
    obj = ref["object"]
    for _ in range(8):
        if obj["type"] == "commit":
            break
        if obj["type"] != "tag":
            raise ValueError("release tag does not reference a commit")
        obj = api.request("GET", f"/git/tags/{obj['sha']}")["object"]
    if obj["type"] != "commit" or obj["sha"] != commit:
        raise ValueError("release tag already points at another commit; never overwrite it")


def publish(api, output, version, commit):
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("release commit must be a full SHA")
    files = verify_release(output, version, commit)
    tag = f"v{version}"
    ensure_tag(api, tag, commit)
    release = api.request("GET", f"/releases/tags/{tag}", missing=True)
    if release and not release["draft"]:
        if sorted(a["name"] for a in release["assets"]) != sorted(p.name for p in files):
            raise ValueError("published release has an unexpected asset set; refusing to replace it")
        print(f"{tag} is already published at the verified commit; leaving it unchanged")
        return release
    if release is None:
        release = api.request("POST", "/releases", {"tag_name": tag, "target_commitish": commit,
            "name": f"restai {tag}", "draft": True, "prerelease": False, "generate_release_notes": True})
    # Failed uploads remain drafts. A rerun replaces only this workflow's assets.
    if set(a["name"] for a in release["assets"]) - set(p.name for p in files):
        raise ValueError("draft contains unrelated assets; refusing to delete them")
    for asset in list(release["assets"]):
        api.request("DELETE", f"/releases/assets/{asset['id']}")
    for path in files:
        uploaded = api.upload(release["upload_url"], path)
        if uploaded.get("state") != "uploaded" or uploaded.get("size") != path.stat().st_size:
            raise ValueError(f"incomplete upload: {path.name}")
    final = api.request("GET", f"/releases/{release['id']}")
    if sorted(a["name"] for a in final["assets"]) != sorted(p.name for p in files):
        raise ValueError("draft asset verification failed")
    # legacy chooses latest by semantic version, not whichever concurrent build finishes last.
    return api.request("PATCH", f"/releases/{release['id']}", {"draft": False, "make_latest": "legacy"})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, type=checked_version)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    api = GitHub(os.environ["GITHUB_REPOSITORY"], os.environ["GH_TOKEN"])
    result = publish(api, args.output, args.version, args.commit)
    print(f"Published {result['html_url']}")
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as report:
            report.write(f"## Release v{args.version}\n\n{result['html_url']}\n\nCommit: `{args.commit}`\n")


if __name__ == "__main__":
    main()
