"""Sends the same calls to the .NET service and the Rust port and requires equal answers and equal Redis data.

    python3 parity.py <dotnet url> <rust url> <redis url> <dotnet env> <rust env> [openapi url of a non-AOT .NET run]
"""
import json
import os
import random
import re
import socket
import sys
import urllib.error
import urllib.request

REF, RUST, REDIS, REF_ENV, RUST_ENV = sys.argv[1:6]
OPENAPI = sys.argv[6] if len(sys.argv) > 6 else None
HEADERS = ("content-type", "etag", "x-template-version", "allow", "cache-control")
STAMP = re.compile(rb"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z")
failures = []
calls = 0


def call(base, method, path, body=None, headers=None):
    data = body.encode() if isinstance(body, str) else body
    request = urllib.request.Request(f"{base}/{path}", data=data, method=method)
    if data is not None:
        request.add_header("content-type", "application/json")
    for name, value in (headers or {}).items():
        request.add_header(name, value)
    try:
        with urllib.request.urlopen(request, timeout=20) as answer:
            return answer.status, answer.headers, answer.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers, error.read()


def check(method, path, body=None, headers=None):
    global calls
    calls += 1
    if body is not None and not isinstance(body, (str, bytes)):
        body = json.dumps(body, ensure_ascii=False)
    answers = []
    for base in (REF, RUST):
        status, got, content = call(base, method, path, body, headers)
        answers.append((status, {h: got[h] for h in HEADERS if got[h]}, STAMP.sub(b"T", content)))
    if answers[0] != answers[1]:
        failures.append(f"{method} {path} {str(body)[:600]} {headers or ''}\n  .net: {answers[0]}\n  rust: {answers[1]}")
    return answers[0]


def redis(*args):
    host, port = REDIS.split(":")
    with socket.create_connection((host, int(port)), timeout=10) as connection:
        stream = connection.makefile("rwb")
        stream.write(b"*%d\r\n" % len(args))
        for arg in args:
            raw = arg if isinstance(arg, bytes) else str(arg).encode()
            stream.write(b"$%d\r\n%s\r\n" % (len(raw), raw))
        stream.flush()

        def read():
            line = stream.readline()[:-2]
            kind, rest = line[:1], line[1:]
            if kind == b"$":
                return None if rest == b"-1" else stream.read(int(rest) + 2)[:-2]
            if kind == b"*":
                return [read() for _ in range(int(rest))]
            if kind == b"-":
                raise RuntimeError(rest.decode())
            return rest

        return read()


def dump(env):
    """Every key of one environment, without the environment prefix or the write times."""
    out = {}
    for key in sorted(redis("KEYS", f"{env}:*")):
        kind = redis("TYPE", key).decode()
        if kind == "string":
            value = STAMP.sub(b"T", redis("GET", key))
        elif kind == "set":
            value = sorted(redis("SMEMBERS", key))
        elif kind == "zset":
            value = redis("ZRANGE", key, 0, -1)
        else:
            flat = redis("HGETALL", key)
            value = sorted((k, STAMP.sub(b"T", v)) for k, v in zip(flat[::2], flat[1::2]))
        out[key[len(env):]] = (kind, value)
    return out


def rule(name, match, fragment, **extra):
    return {"name": name, "dataToMatch": match, "matchFragment": fragment, **extra}


def document(*rules, field="code"):
    return {"aggregationField": field, "templates": list(rules)}


TEXT = "é<\">'&+`\\ / \u00a0\u2028 😀 \n\t\u0001 ß İ"


def api():
    """Every route, its errors, preconditions and history."""
    check("GET", "health")
    check("GET", "v2/templates")
    base = document(
        rule("r1", {"eventId": "e1", "n": ">1.5"}, {"t": TEXT, "x": 1.50, "list": [{"code": "a", "v": 1}]},
             createdAt="2024-03-01T10:20:30.1234567+10:00", tags=["a", None, TEXT]),
        rule("r2", {"country": ["AUS", "nzl"]}, {"list": [{"code": "a", "w": 2}, {"code": "b"}]}, group="g1"),
        rule("r3", {}, {"ended": True}, group="g1", expiresAt="2020-01-01T00:00:00Z"),
        rule("r4", {"eventId": "e1"}, {"later": True}, expiresAt="2099-01-01T00:00:00+02:00", group="g2"),
    )
    check("PUT", "v2/templates/a", base, {"userid": "bob"})
    for path in ("v2/templates/a", "v2/templates/a?includeExpired=true", "v2/templates/A/", "v2/templates/a/rules/r1",
                 "v2/templates/a/rules/r3", "v2/templates/a/rules/r3?includeExpired=true", "v2/templates/a/rules/zz",
                 "v2/templates/a/groups/g1", "v2/templates/a/groups/g1?includeExpired=true", "v2/templates/a/groups/zz",
                 "v2/templates/a/versions", "v2/templates/a/versions/1", "v2/templates/a/versions/9",
                 "v2/templates/zz", "v2/templates/zz/versions", "v2/templates/a%2Fb", "v2/templates/a%20b"):
        check("GET", path)
    events = [{"eventId": "e1", "n": 2, "country": "AUS"}, {"country": ["nzl"]}, {}]
    for body in events + [events, [], 5, "x", [5], None]:
        check("POST", "v2/templates/a/evaluate", json.dumps(body))
        check("POST", "v2/templates/a/explain", json.dumps(body))
    for body in ('{"eventId":', "", '{"a":1,}', "// c\n{}", "[" * 70 + "]" * 70):
        check("POST", "v2/templates/a/evaluate", body)
    check("POST", "v2/templates/a/evaluate", "{}", {"content-type": "text/plain"})
    for templates, sent in (([{"id": "a"}], events), ([{"id": "a"}, {"id": "a", "isOptional": True}], events),
                            ([{"id": "a"}, {"id": "q", "isOptional": True}], events), ([{"id": "q"}], events),
                            ([], events), ([{"id": " "}], events), ([None], events), ([{"id": "a"}], []),
                            ([{"id": "a"}] * 11, events)):
        check("POST", "v2/templates/evaluate", {"templates": templates, "events": sent})
    check("POST", "v2/templates/evaluate", {})

    for bad in ({}, {"templates": None}, {"templates": []}, {"templates": [None]}, [], "null",
                {"templates": [{"name": "x"}]}, {"templates": [{"name": "x", "dataToMatch": {}}]},
                {"templates": [rule("x", 5, {})]}, {"templates": [rule("x", {}, 5)]},
                {"templates": [rule("x", {}, None)]}, {"templates": [rule("x", None, {})]},
                {"templates": [rule("x", {"a": 5, "b": "<{ago(3x)}", "c": {"d": 1}}, {})]},
                {"templates": [rule("x", {"a": ">{ago(zd)}"}, {})]},
                {"templates": [rule("x", {}, {}, group="a\u0001b"), rule("", {"a": 1}, {})]},
                {"templates": [rule("x", {}, {}, createdAt="nope")]}, {"templates": [rule(5, {}, {})]}):
        check("PUT", "v2/templates/bad", bad)
    check("GET", "v2/templates/bad")

    for header in ('"9"', '"1"', 'W/"2"', "*", "junk"):
        check("PUT", "v2/templates/a", base, {"If-Match": header})
    check("PUT", "v2/templates/new", base, {"If-Match": "*"})
    check("PUT", "v2/templates/a/rules/r1", rule("other", {}, {}))
    check("PUT", "v2/templates/a/rules/r1", rule(None, {"x": 5}, {}))
    check("PUT", "v2/templates/a/rules/r1", rule(None, {"eventId": "e2"}, {"k": 1}), {"If-Match": '"0000"'})
    etag = check("GET", "v2/templates/a/rules/r1")[1]["etag"]
    check("PUT", "v2/templates/a/rules/r1", rule(None, {"eventId": "e2"}, {"k": 1}), {"If-Match": etag, "userid": "é"})
    check("PUT", "v2/templates/a/rules/added", rule("added", {}, {"k": TEXT}, group="g2"))
    check("PUT", "v2/templates/zz/rules/r", rule("r", {}, {}))
    check("DELETE", "v2/templates/a/rules/zz")
    check("DELETE", "v2/templates/a/rules/added", headers={"If-Match": '"0000"'})
    check("DELETE", "v2/templates/a/rules/added")

    group = {"rules": [rule("g-a", {"eventId": "e1"}, {"g": 1}), rule("g-b", {}, {"g": TEXT})]}
    check("PUT", "v2/templates/a/groups/g3", group)
    check("PUT", "v2/templates/a/groups/g3", group)
    etag = check("GET", "v2/templates/a/groups/g3")[1]["etag"]
    check("PUT", "v2/templates/a/groups/g3", {"rules": group["rules"][:1]}, {"If-Match": '"0000"'})
    check("PUT", "v2/templates/a/groups/g3", {"rules": group["rules"][:1]}, {"If-Match": etag})
    for bad in ({"rules": []}, {}, {"rules": [rule(None, {}, {})]}, {"rules": [rule("n", {}, {}, group="other")]},
                {"rules": [rule("n", {}, {}), rule("n", {}, {})]}, {"rules": [rule("r1", {}, {})]},
                {"rules": [rule("r2", {}, {})]}, {"aggregationField": "other", "rules": [rule("n", {}, {})]},
                {"rules": [None]}, "null"):
        check("PUT", "v2/templates/a/groups/g3", bad)
    check("PUT", "v2/templates/a/groups/" + "g" * 257, group)
    check("PUT", "v2/templates/made/groups/g", {"rules": [rule("n", {}, {})]})
    check("PUT", "v2/templates/made/groups/g", {"aggregationField": "code", "rules": [rule("n", {}, {})]})
    check("GET", "v2/templates/made")
    check("DELETE", "v2/templates/a/groups/zz")
    check("DELETE", "v2/templates/a/groups/g3", headers={"If-Match": '"0000"'})
    check("DELETE", "v2/templates/a/groups/g3")
    for path in ("v2/templates/a/groups/g3/versions", "v2/templates/a/groups/g3/versions?limit=1",
                 "v2/templates/a/groups/g3/versions?before=4", "v2/templates/a/groups/g1/versions",
                 "v2/templates/a/groups/g3/versions/2", "v2/templates/a/groups/g3/versions/6",
                 "v2/templates/a/groups/g3/versions/99", "v2/templates/a/versions?limit=2",
                 "v2/templates/a/versions?before=3", "v2/templates/a/versions?limit=0",
                 "v2/templates/a/versions?limit=1001", "v2/templates/a/versions?limit=x",
                 "v2/templates/a/versions/abc", "v2/templates/a?includeExpired=1"):
        check("GET", path)
    check("POST", "v2/templates/a/groups/g3/rollback/6", headers={"userid": "eve"})
    check("POST", "v2/templates/a/groups/g3/rollback/99")
    check("POST", "v2/templates/a/groups/zz/rollback/1")
    check("POST", "v2/templates/a/rollback/1")
    check("POST", "v2/templates/a/rollback/999")
    check("GET", "v2/templates/a/versions")

    for method, path in (("PATCH", "v2/templates/a"), ("GET", "v2/templates/a/explain"), ("POST", "v2/templates"),
                         ("GET", "v2/templates/evaluate"), ("GET", "nothing"), ("GET", "v2/templates//evaluate"),
                         ("POST", "health"), ("GET", "openapi/v2.json")):
        check(method, path)
    for i in range(8):
        check("PUT", "v2/templates/promotion-1", document(rule("p", {}, {"i": i}, expiresAt="2020-01-01T00:00:00Z"),
                                                          rule("q", {}, {"i": i}, group="g")))
    check("GET", "v2/templates/promotion-1/versions")
    check("GET", "v2/templates")
    check("DELETE", "v2/templates/made", headers={"If-Match": '"9"'})
    check("DELETE", "v2/templates/made")
    check("DELETE", "v2/templates/made")
    check("PUT", "v2/templates/made", base)


# Small vocabularies, so that conditions, events and fragments collide often.
CONDITIONS = ["AUS", "aus", "!AUS", "Racing-*", "*-Metro", "*mid*", "*", "**", "a*", ">1.5", "<10", "==3", "<=5", ">x",
              ">{ago(1h)}", "<{ago(2d)}", "", "true", "1,000", ">1,000", "é", "ß", ["AUS", "NZL"], ["3"], [], [1],
              True, False, None, {"value": "AUS", "required": True}, {"value": ">2"}]
VALUES = ["AUS", "Aus", "Racing-AUS", "City-Metro", "amidst", "3", "3.0", " 4 ", "1,000", "1000", "11", "true", "TRUE",
          "2000-01-01", "2099-01-01T00:00:00Z", "2099-01-01T00:00:00+10:00", "É", "SS", "", 1, 3, 3.0, 10, 1e3, -2,
          True, False, None, ["AUS"], ["nzl", "x"], [], {"a": "b"}]
FIELDS = ["f0", "f1", "F2", "start"]
LEAVES = [1, 1.50, -0.0, "lit", TEXT, True, None, "{f0}", "{f1}", "{F2}", "{start}", "{nest.a}", "{missing}", "{root}",
          "x {f0} y", "{ago(1h)}", "{a{b}c}"]


def json_logic(random_):
    field = {"var": random_.choice(FIELDS)}
    op = random_.choice(["==ci", "!", "startsWith", "endsWith", "contains", ">", "<", "==", "some", "required", "ago"])
    text = random_.choice(["AUS", "a", "", "Metro", "!AUS"])
    if op == "==ci":
        return {op: [field, random_.choice([text, True, None, 3])]}
    if op == "!":
        return {op: [{"==ci": [field, text]}]}
    if op in ("startsWith", "endsWith", "contains"):
        return {op: [field, text]}
    if op in (">", "<", "=="):
        return {op: [field, random_.choice([1.5, 3, 10])]}
    if op == "some":
        return {op: [field, {"in": [{"var": ""}, ["AUS", "nzl"]]}]}
    if op == "required":
        return {op: [{"==ci": [field, text]}]}
    return {">": [field, {"ago": [2, random_.choice(["d", "h", "m", "x"])]}]}


def fragment(random_):
    out = {}
    for key in random_.sample(["a", "b", "list", "obj", "n"], random_.randint(1, 4)):
        if key == "list":
            out[key] = [{"code": random_.choice(["x", "y", 1, "1", None]), "v": random_.choice(LEAVES),
                         random_.choice(["p", "q"]): random_.choice(LEAVES)} for _ in range(random_.randint(0, 3))]
        elif key == "obj":
            out[key] = {inner: random_.choice(LEAVES) for inner in random_.sample(["i", "j", "k"], 2)}
        else:
            out[key] = random_.choice(LEAVES + [[1, 2], {"z": "{f1}"}])
    return out


def fuzz(rounds, seed=1):
    """Random rules and events through validation, evaluate and explain."""
    random_ = random.Random(seed)
    for round_ in range(rounds):
        rules = []
        for i in range(random_.randint(1, 4)):
            if random_.random() < 0.3:
                clauses = [json_logic(random_) for _ in range(random_.randint(1, 3))]
                match = {"and": clauses} if len(clauses) > 1 else clauses[0]
            else:
                match = {f: random_.choice(CONDITIONS)
                         for f in random_.sample(FIELDS, random_.choices([0, 1, 2], [1, 6, 3])[0])}
            rules.append(rule(f"r{i}", match, fragment(random_)))
        if check("PUT", f"v2/templates/f{round_}", document(*rules))[0] != 200:
            continue
        for _ in range(8):
            event = {f: random_.choice(VALUES) for f in random_.sample(FIELDS, random_.randint(0, 4))}
            event["nest"] = {"a": random_.choice(VALUES)}
            check("POST", f"v2/templates/f{round_}/evaluate", event)
            check("POST", f"v2/templates/f{round_}/explain", event)


def stored():
    ref, rust = dump(REF_ENV), dump(RUST_ENV)
    for key in sorted(set(ref) | set(rust)):
        if ref.get(key) != rust.get(key):
            a, b = str(ref.get(key)), str(rust.get(key))
            at = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
            failures.append(f"redis {key} at {at}\n  .net: {a[max(0, at - 200):at + 200]}\n  rust: {b[max(0, at - 200):at + 200]}")
    return len(ref)


def openapi():
    def without_servers(base):
        body = json.loads(call(base, "GET", "openapi/v1.json")[2])
        body.pop("servers")
        return body

    if without_servers(OPENAPI) != without_servers(RUST):
        failures.append("openapi/v1.json differs from the .NET document: capture src/openapi.json again")


api()
fuzz(int(os.environ.get("ROUNDS", "150")), int(os.environ.get("SEED", "1")))
keys = stored()
if OPENAPI:
    openapi()
print("\n".join(failures[:25]))
print(f"{calls} calls, {keys} Redis keys, {len(failures)} differences")
sys.exit(1 if failures else 0)
