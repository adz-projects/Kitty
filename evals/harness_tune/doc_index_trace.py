"""One run's calls and answer: python doc_index_trace.py <run.json> [result_chars]"""
import json
import sys

sys.stdout.reconfigure(encoding="utf-8")
row, n = json.load(open(sys.argv[1], encoding="utf-8")), int(sys.argv[2]) if len(sys.argv) > 2 else 200
for m in row["messages"]:
    if m["role"] == "assistant":
        for t in json.loads(m["tool_calls"] or "[]"):
            a = t["function"]["arguments"]
            print("CALL", t["function"]["name"], (a if isinstance(a, str) else json.dumps(a))[:230])
    elif m["role"] == "tool":
        print("  ->", len(m["content"]), m["content"][:n].replace("\n", " "))
print(row["final_text"][:1500])
