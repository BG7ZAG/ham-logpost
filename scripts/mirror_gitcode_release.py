#!/usr/bin/env python3
"""将 GitHub Release 的发布产物同步到 GitCode 仓库 Release（幂等，可重复执行）。

用法：
  GITCODE_TOKEN=*** python3 scripts/mirror_gitcode_release.py \
      --repo BG7ZAG/ham-logpost --tag v0.1.0-beta.5 \
      --notes-file RELEASE_NOTES.md --assets release-assets/*

说明：
- 仅调用 GitCode 公开 API v5（https://api.gitcode.com/api/v5）。
- 已存在的同名附件会跳过，不覆盖；可安全重复执行以补齐缺失附件。
- 未配置 GITCODE_TOKEN 时直接跳过并以 0 退出，不阻断发布流程。
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

API_BASE = "https://api.gitcode.com/api/v5"
USER_AGENT = "HamLogPost-ReleaseMirror"


def api_request(method: str, path: str, token: str, params=None, json_body=None, timeout=60):
    url = f"{API_BASE}{path}"
    if params:
        url = f"{url}?{urllib.parse.urlencode(params)}"
    data = None
    headers = {
        "PRIVATE-TOKEN": token,
        "Accept": "application/json",
        "User-Agent": USER_AGENT,
    }
    if json_body is not None:
        data = json.dumps(json_body, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            parsed = None
            if raw:
                try:
                    parsed = json.loads(raw.decode("utf-8"))
                except json.JSONDecodeError:
                    parsed = raw.decode("utf-8", errors="replace")
            return resp.status, parsed
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")[:500]
        return e.code, body
    except urllib.error.URLError as e:
        return 0, f"network error: {e.reason}"


def asset_names(release) -> set[str]:
    if not isinstance(release, dict):
        return set()
    assets = release.get("assets") or []
    names = set()
    for asset in assets:
        if isinstance(asset, dict) and isinstance(asset.get("name"), str):
            names.add(asset["name"])
    return names


def upload_asset(token: str, repo: str, tag: str, file_path: Path) -> bool:
    encoded_tag = urllib.parse.quote(tag, safe="")
    status, data = api_request(
        "GET",
        f"/repos/{repo}/releases/{encoded_tag}/upload_url",
        token,
        params={"file_name": file_path.name, "access_token": token},
    )
    if status not in (200, 201) or not isinstance(data, dict) or not data.get("url"):
        print(f"  ! 获取上传地址失败 [{file_path.name}]: HTTP {status} {data}")
        return False
    upload_url = data["url"]
    headers = {
        "User-Agent": USER_AGENT,
        "Content-Type": "application/octet-stream",
    }
    if isinstance(data.get("headers"), dict):
        for key, value in data["headers"].items():
            if isinstance(key, str) and isinstance(value, str):
                headers[key] = value
    payload = file_path.read_bytes()
    req = urllib.request.Request(upload_url, data=payload, method="PUT", headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=300) as resp:
            if 200 <= resp.status < 300:
                print(f"  + 已上传 {file_path.name} ({len(payload)} 字节)")
                return True
            print(f"  ! 上传失败 [{file_path.name}]: HTTP {resp.status}")
            return False
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")[:300]
        print(f"  ! 上传失败 [{file_path.name}]: HTTP {e.code} {body}")
        return False
    except urllib.error.URLError as e:
        print(f"  ! 上传失败 [{file_path.name}]: {e.reason}")
        return False


def main() -> int:
    parser = argparse.ArgumentParser(description="Mirror GitHub Release assets to GitCode")
    parser.add_argument("--repo", default="BG7ZAG/ham-logpost")
    parser.add_argument("--tag", required=True)
    parser.add_argument("--notes-file", default="")
    parser.add_argument("--commit", default="", help="tag 指向的提交 SHA（tag 尚未同步到 GitCode 时用于创建）")
    parser.add_argument("--assets", nargs="*", default=[])
    args = parser.parse_args()

    token = os.environ.get("GITCODE_TOKEN", "").strip()
    if not token:
        print("GITCODE_TOKEN 未配置，跳过 GitCode Release 同步")
        return 0

    assets = [Path(p) for p in args.assets if Path(p).is_file()]
    if not assets:
        print("未找到需要同步的发布附件，跳过")
        return 0

    tag = args.tag.strip()
    name = tag
    body = ""
    if args.notes_file:
        notes_path = Path(args.notes_file)
        if notes_path.is_file():
            body = notes_path.read_text(encoding="utf-8").strip()
    if not body:
        body = f"HamLogPost {tag}"

    release_status = "pre" if "-" in tag else "latest"
    encoded_tag = urllib.parse.quote(tag, safe="")
    print(f"同步 Release {tag} 到 GitCode {args.repo} ...")

    status, release = api_request("GET", f"/repos/{args.repo}/releases/tags/{encoded_tag}", token)
    if status == 200 and isinstance(release, dict):
        print(f"Release 已存在，复用并补齐缺失附件")
        existing = asset_names(release)
        release_id = release.get("id")
        current_body = release.get("body")
        current_name = release.get("name")
        if release_id is not None and (current_body != body or current_name != name):
            patch_status, _ = api_request(
                "PATCH",
                f"/repos/{args.repo}/releases/{release_id}",
                token,
                json_body={"tag_name": tag, "name": name, "body": body},
            )
            if patch_status in (200, 201):
                print("  + 已更新 Release 说明")
            else:
                print(f"  ! 更新 Release 说明失败: HTTP {patch_status}")
    else:
        create_body = {
            "tag_name": tag,
            "name": name,
            "body": body,
            "release_status": release_status,
        }
        if args.commit:
            create_body["target_commitish"] = args.commit
        status, release = api_request(
            "POST",
            f"/repos/{args.repo}/releases",
            token,
            json_body=create_body,
        )
        if status not in (200, 201) or not isinstance(release, dict):
            print(f"创建 GitCode Release 失败: HTTP {status} {release}")
            return 1
        print("  + 已创建 GitCode Release")
        existing = asset_names(release)

    failed = 0
    for asset in assets:
        if asset.name in existing:
            print(f"  = 已存在，跳过 {asset.name}")
            continue
        if not upload_asset(token, args.repo, tag, asset):
            failed += 1

    # 上传后回读确认附件列表
    status, release = api_request("GET", f"/repos/{args.repo}/releases/tags/{encoded_tag}", token)
    if status == 200 and isinstance(release, dict):
        final_names = asset_names(release)
        missing = [a.name for a in assets if a.name not in final_names]
        if missing:
            print(f"上传后校验缺少附件: {', '.join(missing)}")
            return 1
        print(f"GitCode Release {tag} 同步完成，共 {len(final_names)} 个附件")
    else:
        print(f"回读 GitCode Release 失败: HTTP {status}")
        return 1
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
