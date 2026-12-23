"""Exercise a running Everything plugin using only isolated synthetic fixtures.

Run with Python 3.10+: python tests/live_host.py
The installed plugin must match Cargo.toml; override --expected-version for a baseline.
By default no Everything settings are modified. --auth-token-test temporarily edits
Plugins.ini and restarts the Everything UI process, restoring the original file in a
finally block. Fixtures and JSON results stay in target/.
"""

import argparse
import concurrent.futures
import csv
import hashlib
import http.client
import json
import os
import re
from pathlib import Path
import socket
import subprocess
import time
import uuid


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def main():
    repo = Path(__file__).resolve().parents[1]
    version = re.search(r'^version\s*=\s*"([^"]+)"',
                        (repo / "Cargo.toml").read_text(encoding="utf-8"), re.MULTILINE).group(1)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=8285)
    parser.add_argument("--expected-version", default=version)
    parser.add_argument("--index-timeout", type=float, default=120,
                        help="Seconds to wait for the real host index after startup")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--fixture-parent", type=Path, default=repo / "target",
                        help="Already indexed directory for isolated host tests")
    parser.add_argument("--journal-timeout", type=float, default=75,
                        help="Seconds to wait for journal events (0 skips the event test)")
    parser.add_argument("--auth-token-test", action="store_true",
                        help="Temporarily set mcp_auth_token and restart the Everything UI, then restore")
    parser.add_argument("--everything-exe", type=Path,
                        default=Path(r"C:\Program Files\Everything\Everything.exe"),
                        help="Everything.exe used by --auth-token-test for -exit/restart")
    args = parser.parse_args()
    marker = "mcp-live-" + uuid.uuid4().hex[:12]
    root = (args.fixture_parent / marker).resolve()
    fixtures = root / "fixtures"
    report = {"expected_version": args.expected_version, "fixture_root": str(fixtures),
              "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "checks": []}

    def rpc(method, params=None, headers=None, envelope=None):
        body = envelope if envelope is not None else {
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}}
        connection = http.client.HTTPConnection("127.0.0.1", args.port, timeout=15)
        try:
            connection.request("POST", "/mcp", json.dumps(body).encode("utf-8"),
                               {"Content-Type": "application/json", **(headers or {})})
            response = connection.getresponse()
            data = response.read()
            return response.status, dict(response.getheaders()), json.loads(data) if data else None
        finally:
            connection.close()

    def tool(name, arguments):
        status, _, result = rpc("tools/call", {"name": name, "arguments": arguments})
        check(status == 200 and "result" in result, str(result))
        output = result["result"]
        text = output["content"][0]["text"]
        try:
            data = json.loads(text)
        except json.JSONDecodeError:
            data = text
        return output, data

    def success(name, arguments):
        output, data = tool(name, arguments)
        check(not output.get("isError"), str(data))
        return data

    def case(name, action):
        started = time.monotonic()
        try:
            detail = action()
            row = {"name": name, "status": "pass", "detail": detail}
        except Exception as error:
            row = {"name": name, "status": "fail", "detail": str(error)}
        row["elapsed_ms"] = round((time.monotonic() - started) * 1000)
        report["checks"].append(row)
        print(f"{row['status'].upper():4} {name} ({row['elapsed_ms']} ms)", flush=True)

    def handshake():
        _, _, result = rpc("initialize", {"protocolVersion": "2024-11-05",
            "capabilities": {}, "clientInfo": {"name": "isolated-live-test", "version": "1"}})
        report["actual_version"] = result["result"]["serverInfo"]["version"]
        check(report["actual_version"] == args.expected_version,
              f"installed {report['actual_version']}; expected {args.expected_version}")
        return report["actual_version"]

    case("installed version / legacy handshake", handshake)
    if report["checks"][-1]["status"] == "pass":
        (fixtures / "nested").mkdir(parents=True)
        (fixtures / "excluded").mkdir()
        (fixtures / "alpha.txt").write_text("first\nneedle 中文🙂\nlast\nneedle twice\n", encoding="utf-8")
        (fixtures / "nested" / "beta.txt").write_text("needle nested\n", encoding="utf-8")
        (fixtures / "excluded" / "ignored.txt").write_text("needle excluded\n", encoding="utf-8")
        (fixtures / "utf16.txt").write_text("一行\nneedle 宽字符🙂\n", encoding="utf-16")
        (fixtures / "binary.dat").write_bytes(b"\0\x01\x02binary" * 500)
        (fixtures / "fake.exe").write_text("needle extension\n", encoding="utf-8")
        (fixtures / ".env").write_text("SYNTHETIC_TEST_VALUE=not-a-secret\n", encoding="utf-8")
        (fixtures / "id_rsa").write_text("SYNTHETIC_TEST_VALUE\n", encoding="utf-8")
        with (fixtures / "oversized.txt").open("wb") as stream:
            # Metadata exercises the size guard; zero-filled content avoids
            # adding megabytes of synthetic text to the user's content index.
            stream.seek(8 * 1024 * 1024)
            stream.write(b"\0")
        folder = {"folder": str(fixtures)}

        def indexed():
            deadline = time.monotonic() + args.index_timeout
            data = None
            while time.monotonic() < deadline:
                try:
                    data = success("search_in_folder", {**folder, "pattern": "ext:txt", "timeout_ms": 1000})
                    if data["total"] == 5:
                        return "5 synthetic text files indexed"
                except (AssertionError, OSError) as error:
                    data = str(error)
                time.sleep(0.25)
            raise AssertionError(f"index did not converge: {data}")

        case("wait for host index", indexed)

        def search():
            data = success("search_in_folder", {**folder, "pattern": "ext:txt", "max_results": 2})
            check(data["total"] == 5 and data["count"] == 2 and data["truncated"], str(data))
            rest = success("search_in_folder", {**folder, "pattern": "ext:txt", "offset": 2})
            names = [r["name"] for r in data["results"] + rest["results"]]
            check(len(set(names)) == 5 and names == sorted(names), str(names))
            descending = success("search_in_folder", {**folder, "pattern": "ext:txt", "descending": True})
            check([r["name"] for r in descending["results"]] == list(reversed(names)), "descending order")
            count = success("count", {**folder, "pattern": "ext:txt", "exclude": ["\\excluded\\"]})
            check(count["count"] == 4, str(count))
            return "recursive scope, exclusion, ascending/descending sort and pagination"

        case("search / count / pagination", search)

        def children():
            data = success("list_folder", folder)
            names = {r["name"] for r in data["items"]}
            check(len(names) == 9 and "nested" in names and "beta.txt" not in names, str(names))
        case("list immediate children", children)

        def text_read():
            output, data = tool("read_file", {"path": str(fixtures / "alpha.txt"), "start_line": 2, "max_lines": 2})
            check(not output.get("isError"), str(data))
            check(data["total_lines"] == 4 and data["next_start_line"] == 4, str(data))
            check("needle 中文🙂\nlast" in output["content"][1]["text"], str(output))
            output, data = tool("read_file", {"path": str(fixtures / "utf16.txt")})
            check(not output.get("isError") and "宽字符🙂" in output["content"][1]["text"], str(data))
        case("read Unicode / UTF-16 / line window", text_read)

        def rejections():
            for filename, code in [(".env", "PATH_DENIED"), ("id_rsa", "PATH_DENIED"),
                                   ("binary.dat", "BINARY_CONTENT"), ("fake.exe", "BINARY_CONTENT"),
                                   ("oversized.txt", "TOO_LARGE"), ("nested", "PATH_IS_DIRECTORY")]:
                output, data = tool("read_file", {"path": str(fixtures / filename)})
                check(output.get("isError") and data["code"] == code, f"{filename}: {data}")
        case("read sensitive / binary / oversized / directory rejection", rejections)

        def grep_modes():
            for mode, key, expected in [("content", "matches", 4), ("filesWithMatches", "files", 3),
                                        ("count", "counts", 3)]:
                data = success("grep", {**folder, "pattern": "needle", "output_mode": mode,
                    "filter": "ext:txt", "exclude": ["\\excluded\\"]})
                check(len(data[key]) == expected, str(data))
                if mode == "count":
                    check(sum(r["count"] for r in data[key]) == 4, str(data))
            return "all three output modes and exclusions"
        case("grep modes and exclusions", grep_modes)

        def skipped_files():
            data = success("grep", {**folder, "pattern": "needle"})
            check(data["files_skipped"] >= 5, str(data))
            check(data["bytes_scanned"] >= 4096, "binary sniff must count toward actual bytes read")
            return "sensitive, binary and oversized candidates skipped; sniff reads charged"
        case("grep skipped files and read accounting", skipped_files)

        def summary():
            data = success("folder_summary", {**folder, "top_extensions": 5})
            check(data["files_count"] >= 5 and data["folders_count"] >= 2, str(data))
            check(data["total_file_bytes"] > 0, str(data))
            exts = {e["extension"]: e for e in data["top_extensions"]}
            check(".txt" in exts and exts[".txt"]["count"] >= 5, str(exts))
            return "folder_summary counts, bytes and top extensions"
        case("folder_summary", summary)

        def sort_and_longline():
            sort_dir = root / "sort_fixtures"
            sort_dir.mkdir()
            (sort_dir / "long.log").write_text(
                "A" * 20000 + "MIDDLEMARK" + "B" * 20000 + "\n", encoding="utf-8")
            base = time.time() - 300
            for i, name in enumerate(["a.zzz", "m.bbb", "z.aaa"]):
                p = sort_dir / name
                p.write_text("x", encoding="utf-8")
                os.utime(p, (base + i * 100, base + i * 100))
            sort_folder = {"folder": str(sort_dir)}
            deadline = time.monotonic() + args.index_timeout
            while time.monotonic() < deadline:
                try:
                    if success("count", {**sort_folder, "pattern": "ext:zzz;bbb;aaa"})["count"] == 3:
                        break
                except (AssertionError, OSError):
                    pass
                time.sleep(0.25)
            else:
                raise AssertionError("sort fixtures were not indexed")

            def ordered(sort, descending):
                data = success("search_in_folder", {**sort_folder,
                    "pattern": "ext:zzz;bbb;aaa", "sort": sort, "descending": descending})
                return [r["name"] for r in data["results"]]

            check(ordered("extension", False) == ["z.aaa", "m.bbb", "a.zzz"], "extension ascending")
            check(ordered("extension", True) == ["a.zzz", "m.bbb", "z.aaa"], "extension descending")
            check(ordered("accessed", False) == ["a.zzz", "m.bbb", "z.aaa"], "accessed ascending")
            check(ordered("accessed", True) == ["z.aaa", "m.bbb", "a.zzz"], "accessed descending")
            output, meta = tool("read_file", {"path": str(sort_dir / "long.log"), "max_lines": 1})
            check(not output.get("isError") and meta["clipped_lines"] == 1, str(meta))
            output, meta = tool("read_file", {"path": str(sort_dir / "long.log"),
                "max_lines": 1, "char_offset": 20000})
            check(not output.get("isError") and meta["char_offset"] == 20000, str(meta))
            check(output["content"][1]["text"].startswith("MIDDLEMARK"), str(output)[:300])
            return "extension/accessed sort both directions and char_offset paging"
        case("extension/accessed sort and read_file char_offset", sort_and_longline)

        def hardened_paths():
            for arguments, needle in [
                ({"folder": r"C:\proj::$DATA", "pattern": "*"}, "alternate-data-stream"),
                ({"folder": r"\\.\pipe\evil", "pattern": "*"}, "device"),
                ({"folder": r"\\server\share:stream", "pattern": "*"}, "alternate-data-stream"),
            ]:
                _, _, resp = rpc("tools/call", {"name": "search_in_folder", "arguments": arguments})
                msg = json.dumps(resp, ensure_ascii=False)
                check("error" in resp or resp.get("result", {}).get("isError"), msg)
                check(needle in msg, msg)
            for path, needle in [(r"C:\proj\.env::$DATA", "alternate-data-stream"),
                                 (r"\\server\share\file.txt", "UNC"),
                                 (r"C:\x\CON", "reserved")]:
                _, _, resp = rpc("tools/call", {"name": "read_file", "arguments": {"path": path}})
                msg = json.dumps(resp, ensure_ascii=False)
                check("error" in resp or resp.get("result", {}).get("isError"), msg)
                check(needle.lower() in msg.lower(), msg)
            return "ADS/device/UNC/reserved names rejected before reaching the host"
        case("ADS / device / UNC path hardening", hardened_paths)

        def global_search():
            data = success("search_everywhere", {"pattern": f'path:"{marker}" ext:txt'})
            check(data.get("total") == 5, str(data))
        case("global search scoped by unique marker", global_search)

        def concurrent_queries():
            def run(i):
                pattern = "alpha.txt" if i % 2 == 0 else "beta.txt"
                data = success("search_in_folder", {**folder, "pattern": pattern})
                check(data["count"] == 1 and data["results"][0]["name"] == pattern, str(data))
            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as executor:
                list(executor.map(run, range(24)))
            for _ in range(4):
                tool("search_in_folder", {**folder, "pattern": "ext:txt", "timeout_ms": 1})
            check(success("count", {**folder, "pattern": "ext:txt"})["count"] == 5, "recovery failed")
            return "24 concurrent requests plus short deadlines and recovery"
        case("concurrent host callbacks / timeout recovery", concurrent_queries)

        def modern():
            status, _, result = rpc("tools/list", {"_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28"}},
                {"MCP-Protocol-Version": "2026-07-28"})
            check(status == 200 and result["result"]["resultType"] == "complete", str(result))
            tools = {t["name"] for t in result["result"]["tools"]}
            check(len(tools) == 9 and "folder_summary" in tools, f"tool count: {sorted(tools)}")
            versions = rpc("server/discover", {"_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28"}},
                {"MCP-Protocol-Version": "2026-07-28"})[2]["result"]["supportedVersions"]
            for v in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25", "2026-07-28"]:
                check(v in versions, f"missing protocol version {v}: {versions}")
            batch_status, _, batch_resp = rpc("", envelope=[
                {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": "read_file",
                    "arguments": {"path": str(fixtures / "alpha.txt"), "tail_lines": 1},
                    "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}}
            ], headers={"MCP-Protocol-Version": "2026-07-28"})
            check(batch_status == 200 and isinstance(batch_resp, list) and len(batch_resp) == 2, str(batch_resp))
            check("structuredContent" in batch_resp[1]["result"], str(batch_resp[1]))
        case("modern protocol, batching, structuredContent and tail_lines", modern)

        def release_compatibility():
            data = success("grep", {**folder, "pattern": "needle"})
            check(data["binary_skipped"] == 2, str(data))
            check(data["files_skipped"] >= data["binary_skipped"], str(data))
            diagnostics = success("server_diagnostics", {})
            check("formats" in diagnostics["content_indexing"], "missing indexed-format diagnostic")
            check(diagnostics["content_indexing"].get("apply_error") is None, str(diagnostics["content_indexing"]))
            check(all("total_ms" in row for row in diagnostics["stats"]["tools"]), "missing timing counters")
            return "1.4.1 binary counter, indexed formats and precise timing fields retained"
        case("previous release response compatibility", release_compatibility)

        def envelopes():
            for body in [{}, {"jsonrpc": "1.0", "id": 1, "method": "ping"},
                         {"jsonrpc": "2.0", "id": {}, "method": "ping"}]:
                _, _, result = rpc("", envelope=body)
                check(result["error"]["code"] == -32600, str(result))
                check("id" in result, "error response omitted id")
            status, _, result = rpc("", envelope={"jsonrpc": "2.0", "id": None, "method": "ping"})
            check(status == 200 and result["id"] is None and "result" in result, str(result))
        case("invalid envelopes / explicit null id", envelopes)

        def cors():
            origin = "http://localhost:3000"
            _, headers, _ = rpc("ping", headers={"Origin": origin})
            headers = {k.lower(): v for k, v in headers.items()}
            check(headers.get("access-control-allow-origin") == origin, str(headers))
            check("Origin" in headers.get("vary", ""), str(headers))
            status, _, _ = rpc("ping", headers={"Origin": "https://invalid.example"})
            check(status == 403, str(status))
        case("CORS and rejected remote Origin", cors)

        def framing():
            for extra in ["Content-Length: 2\r\nContent-Length: 3\r\n",
                          "Transfer-Encoding: chunked\r\nContent-Length: 2\r\n"]:
                with socket.create_connection(("127.0.0.1", args.port), timeout=5) as stream:
                    stream.sendall(("POST / HTTP/1.1\r\nHost: localhost\r\n" + extra + "\r\n{}").encode())
                    stream.shutdown(socket.SHUT_WR)
                    status = stream.recv(4096).split(b"\r\n")[0]
                    check(b"400" in status, repr(status))
        case("conflicting HTTP framing", framing)

        def journal():
            output, data = tool("index_changes", {"path": str(fixtures), "max_results": 50})
            if output.get("isError"):
                check("journal_log" in str(data), str(data))
                return "journal disabled: actionable prerequisite error verified; events not tested"
            return f"journal enabled: {data['count']} fixture events observed"
        case("journal prerequisite / fixture-only query", journal)

        def keep_alive():
            connection = http.client.HTTPConnection("127.0.0.1", args.port, timeout=10)
            try:
                for request_id in (11, 12):
                    connection.request("POST", "/",
                        json.dumps({"jsonrpc": "2.0", "id": request_id, "method": "ping"}),
                        {"Content-Type": "application/json"})
                    response = connection.getresponse()
                    data = json.loads(response.read())
                    check(response.status == 200 and data.get("id") == request_id,
                          f"{response.status} {data}")
            finally:
                connection.close()
            return "two ping requests reused one HTTP/1.1 connection"
        case("HTTP Keep-Alive connection reuse", keep_alive)

        def chunked_expect():
            payload = json.dumps({"jsonrpc": "2.0", "id": 7, "method": "ping"}).encode()
            chunk = f"{len(payload):X}\r\n".encode() + payload + b"\r\n0\r\n\r\n"
            with socket.create_connection(("127.0.0.1", args.port), timeout=10) as stream:
                stream.sendall((
                    "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n"
                    "Content-Type: application/json\r\n"
                    "Transfer-Encoding: chunked\r\n"
                    "Expect: 100-continue\r\n"
                    "Connection: close\r\n\r\n").encode())
                buffer = b""
                while b"\r\n\r\n" not in buffer:
                    part = stream.recv(4096)
                    if not part:
                        break
                    buffer += part
                check(b"100 Continue" in buffer, repr(buffer[:200]))
                stream.sendall(chunk)
                while True:
                    part = stream.recv(65536)
                    if not part:
                        break
                    buffer += part
            rest = buffer.split(b"\r\n\r\n", 1)[1]
            status_line, _, body = rest.partition(b"\r\n\r\n")
            check(b"200" in status_line, repr(status_line))
            check(b'"id":7' in body or b'"id": 7' in body, repr(body[:300]))
            return "chunked body with Expect: 100-continue returned 200"
        case("HTTP chunked + Expect: 100-continue", chunked_expect)

        def journal_events():
            if args.journal_timeout <= 0:
                return "skipped (--journal-timeout 0)"
            jdir = root / "journal_events"
            jdir.mkdir()
            created = jdir / "probe.txt"
            created.write_text("journal-one\n", encoding="utf-8")
            time.sleep(1.1)
            created.write_text("journal-one\njournal-two\n", encoding="utf-8")
            renamed = jdir / "probe-renamed.txt"
            created.rename(renamed)
            renamed.unlink()
            deadline = time.monotonic() + args.journal_timeout
            last = None
            while time.monotonic() < deadline:
                output, data = tool("index_changes", {"path": str(jdir), "max_results": 100})
                if not output.get("isError"):
                    rows = data.get("changes", [])
                    actions = {row.get("action") for row in rows}
                    has_rename = any(row.get("action") == "renamed"
                                     and str(row.get("new_path") or "").lower().endswith("probe-renamed.txt")
                                     for row in rows)
                    if {"created", "modified", "deleted"} <= actions and has_rename:
                        return f"created/modified/renamed/deleted observed ({len(rows)} rows)"
                    last = sorted(a for a in actions if a)
                else:
                    last = data
                time.sleep(2)
            raise AssertionError(f"journal events not observed within {args.journal_timeout}s: {last}")
        case("journal created/modified/renamed/deleted events", journal_events)

        def auth_token_live():
            exe = args.everything_exe
            plugins_ini = Path(os.environ["APPDATA"]) / "Everything" / "Plugins.ini"
            check(exe.is_file(), f"Everything.exe not found: {exe}")
            check(plugins_ini.is_file(), f"Plugins.ini not found: {plugins_ini}")
            original = plugins_ini.read_bytes()
            if original.startswith(b"\xff\xfe"):
                text, encoding = original[2:].decode("utf-16-le"), "utf-16-le"
            elif original.startswith(b"\xfe\xff"):
                text, encoding = original[2:].decode("utf-16-be"), "utf-16-be"
            else:
                text, encoding = original.decode("utf-8-sig"), "utf-8"
            if re.search(r"(?m)^mcp_auth_token=[ \t]*\S+", text):
                return "skipped: mcp_auth_token already configured"

            def encode_like(value):
                if encoding == "utf-16-le":
                    return b"\xff\xfe" + value.encode("utf-16-le")
                if encoding == "utf-16-be":
                    return b"\xfe\xff" + value.encode("utf-16-be")
                return value.encode("utf-8")

            def ui_pids():
                output = subprocess.run(
                    ["tasklist", "/FI", "IMAGENAME eq Everything.exe", "/FO", "CSV", "/NH"],
                    capture_output=True, text=True, check=False).stdout
                pids = []
                for row in csv.reader(output.splitlines()):
                    if len(row) >= 4 and row[0].lower() == "everything.exe" and row[3].strip() != "0":
                        try:
                            pids.append(int(row[1]))
                        except ValueError:
                            pass
                return pids

            def wait_port(up):
                deadline = time.monotonic() + 90
                while time.monotonic() < deadline:
                    try:
                        with socket.create_connection(("127.0.0.1", args.port), timeout=1):
                            if up:
                                return
                    except OSError:
                        if not up:
                            return
                    time.sleep(0.5)
                raise AssertionError(f"port {args.port} did not become {'ready' if up else 'closed'}")

            def stop_everything():
                subprocess.run([str(exe), "-exit"], check=False)
                wait_port(False)
                deadline = time.monotonic() + 120
                while time.monotonic() < deadline:
                    if not ui_pids():
                        return
                    time.sleep(0.5)
                raise AssertionError(f"Everything UI did not exit: {ui_pids()}")

            def start_everything():
                subprocess.Popen([str(exe)], close_fds=True)
                wait_port(True)

            token = "live-auth-" + uuid.uuid4().hex
            stored = "sha256:" + hashlib.sha256(token.encode()).hexdigest()
            newline = "\r\n" if "\r\n" in text else "\n"
            lines = text.splitlines(keepends=True)
            section = next((i for i, line in enumerate(lines)
                            if line.strip().lower() == "[everything_mcp64.dll]"), None)
            check(section is not None, "Plugins.ini has no [everything_mcp64.dll] section")
            end = next((i for i in range(section + 1, len(lines))
                        if lines[i].strip().startswith("[")), len(lines))
            existing = [i for i in range(section + 1, end)
                        if lines[i].lower().startswith("mcp_auth_token=")]
            if existing:
                lines[existing[0]] = f"mcp_auth_token={stored}{newline}"
                for index in reversed(existing[1:]):
                    del lines[index]
            else:
                if not lines[section].endswith(("\n", "\r")):
                    lines[section] += newline
                lines.insert(section + 1, f"mcp_auth_token={stored}{newline}")
            changed = "".join(lines)

            try:
                stop_everything()
                plugins_ini.write_bytes(encode_like(changed))
                start_everything()
                status, _, _ = rpc("ping")
                check(status == 401, f"unauthenticated ping returned {status}")
                status, headers, _ = rpc("ping", headers={"Authorization": "Bearer wrong"})
                check(status == 401, f"wrong token returned {status}")
                status, _, data = rpc("ping", headers={"Authorization": f"Bearer {token}"})
                check(status == 200 and data.get("id") == 1, f"valid token: {status} {data}")
                status, _, result = rpc("tools/call", {"name": "server_diagnostics", "arguments": {}},
                                        headers={"Authorization": f"Bearer {token}"})
                check(status == 200, f"diagnostics: {status}")
                diagnostics = json.loads(result["result"]["content"][0]["text"])
                check(diagnostics.get("server", {}).get("auth_enabled") is True,
                      f"auth_enabled: {diagnostics.get('server', {}).get('auth_enabled')}")
                stop_everything()
                persisted = plugins_ini.read_bytes()
                if persisted.startswith(b"\xff\xfe"):
                    persisted_text = persisted[2:].decode("utf-16-le")
                elif persisted.startswith(b"\xfe\xff"):
                    persisted_text = persisted[2:].decode("utf-16-be")
                else:
                    persisted_text = persisted.decode("utf-8-sig")
                check(token not in persisted_text, "plaintext token was written to Plugins.ini")
                check(stored in persisted_text, "hashed token missing from Plugins.ini")
            finally:
                if ui_pids():
                    try:
                        stop_everything()
                    except Exception:
                        pass
                plugins_ini.write_bytes(original)
                if not ui_pids():
                    start_everything()
            status, _, _ = rpc("ping")
            check(status == 200, f"unauth ping after restore returned {status}")
            return "401 without/wrong token, 200 + auth_enabled with Bearer, hash only on disk, restored"
        if args.auth_token_test:
            case("bearer auth live (temporary config + restart + restore)", auth_token_live)

    root.mkdir(parents=True, exist_ok=True)
    destination = args.output or root / "report.json"
    destination.parent.mkdir(parents=True, exist_ok=True)
    report["passed"] = sum(row["status"] == "pass" for row in report["checks"])
    report["failed"] = sum(row["status"] == "fail" for row in report["checks"])
    destination.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"Report: {destination.resolve()}")
    return int(report["failed"] > 0)


if __name__ == "__main__":
    raise SystemExit(main())
