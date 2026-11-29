#!/usr/bin/env python3
"""Example NDJSON stdio worker plugin for where-gemma."""

import json
import sys
import uuid


def handle(req):
    if req.get("type") == "query":
        q = req.get("query", "").strip().lower()
        val = str(uuid.uuid4())
        shown = val.upper() if q == "upper" else val
        return {
            "type": "results",
            "id": req["id"],
            "items": [
                {
                    "id": "uuid-v4",
                    "title": shown,
                    "subtitle": "Random UUID v4",
                    "icon": "terminal",
                    "verb": "Copy",
                    "priority": 90,
                    "preview": {
                        "kind": "hero",
                        "value": shown,
                        "detail": "Random UUID v4",
                    },
                    "action": {"kind": "copy", "text": shown},
                    "secondary": {
                        "verb": "Copy uppercase",
                        "action": {"kind": "copy", "text": val.upper()},
                    },
                }
            ],
        }
    return {"type": "activated", "ok": True}


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        resp = handle(json.loads(line))
        print(json.dumps(resp), flush=True)


if __name__ == "__main__":
    main()
