"""Throughput and latency of evaluate on deep events, one server at a time.

    python3 load.py <url> [seconds] [connections]
"""
import http.client
import json
import multiprocessing
import sys
import time
import urllib.parse


def deep(i):
    form = [{"date": "2023-07-01T00:00:00Z", "venue": "Canterbury Park", "position": f + 1, "starters": 9, "margin": 1.25 * f}
            for f in range(4)]
    return {
        "name": f"Race {i} - Maiden Special Weight", "eventId": f"10820{i}", "raceNumber": i % 8, "state": "MN",
        "eventType": "Sport-Soccer" if i % 3 == 0 else "Racing-Thoroughbred", "country": "USA", "isFuture": False,
        "startTime": "2023-07-30T00:07:00Z", "class": "MAIDEN SPECIAL WEIGHT",
        "venue": {"code": "CBY", "latitude": 44.7, "track": {"condition": "Fast", "notes": {"rail": "3 metres out"}}},
        "competitors": [{"id": f"c{i}-{c}", "name": f"Runner Number {c}", "number": c + 1, "weight": 55.5 + c,
                         "trainer": {"id": f"t{c}", "name": f"Trainer {c}", "wins": 100 + c},
                         "attributes": {"colour": "bay", "age": 4 + c % 3, "silks": "red and white"}, "form": form}
                        for c in range(8)],
        "markets": [{"id": f"m{i}-{m}", "type": "winner", "bettingOpen": True,
                     "selections": [{"id": f"s{m}-{s}", "name": f"Runner Number {s}", "price": 2.5 + s} for s in range(8)]}
                    for m in range(3)],
    }


def rules(count):
    matches = [{"eventType": "Racing-*"}, {"country": ["USA", "AUS"]}, {"raceNumber": ">3"}, {"state": "!VIC"},
               {"eventType": "Sport-*"}]
    return {"aggregationField": "code", "templates": [
        {"name": f"r{r}", "dataToMatch": matches[r % len(matches)],
         "matchFragment": {"products": [{"code": f"P{r % 7}", "name": "{name}", "margin": 1.05, "enabled": True}]}}
        for r in range(count)]}


def client(url, body, until, results):
    target = urllib.parse.urlparse(url)
    connection = http.client.HTTPConnection(target.hostname, target.port)
    times = []
    while time.time() < until:
        started = time.perf_counter()
        connection.request("POST", target.path, body, {"content-type": "application/json"})
        answer = connection.getresponse()
        answer.read()
        if answer.status != 200:
            raise SystemExit(f"status {answer.status}")
        times.append(time.perf_counter() - started)
    results.put(times)


def run(url, body, seconds, connections):
    results = multiprocessing.Queue()
    until = time.time() + seconds
    workers = [multiprocessing.Process(target=client, args=(url, body, until, results)) for _ in range(connections)]
    for worker in workers:
        worker.start()
    times = sorted(t for _ in workers for t in results.get())
    for worker in workers:
        worker.join()
    return len(times) / seconds, times[int(len(times) * 0.99)] * 1000


if __name__ == "__main__":
    base = sys.argv[1]
    seconds = int(sys.argv[2]) if len(sys.argv) > 2 else 10
    connections = int(sys.argv[3]) if len(sys.argv) > 3 else 16
    for name, events, count in (("100 deep events, 10 rules", 100, 10), ("100 deep events, 100 rules", 100, 100),
                                ("1 deep event, 10 rules", 1, 10)):
        template = f"{base}/v2/templates/load{count}"
        target = urllib.parse.urlparse(template)
        setup = http.client.HTTPConnection(target.hostname, target.port)
        setup.request("PUT", target.path, json.dumps(rules(count)), {"content-type": "application/json"})
        assert setup.getresponse().status == 200
        body = json.dumps([deep(i) for i in range(events)] if events > 1 else deep(7)).encode()
        run(template + "/evaluate", body, 3, connections)
        rate, p99 = run(template + "/evaluate", body, seconds, connections)
        print(f"{name} ({len(body) // 1024} KB): {rate:,.0f} req/s, p99 {p99:.1f} ms")
