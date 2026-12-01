#!/usr/bin/env python3
"""Refresh prices.json from models.dev.

Every model in prices.json names its first-party provider, and its rates are
taken from that provider's entry (resellers list the same model at other
prices). New Anthropic models are added. Prints a Markdown summary of what
changed, for the pull request the scheduled workflow opens; prints nothing
when nothing did.

Standard library only: python3 scripts/update_prices.py [prices.json]
"""

import datetime
import json
import sys
import urllib.request

SOURCE = "https://models.dev/api.json"
FIELDS = ("input", "output", "cache_read", "cache_write")
# Providers whose every priced model is added, not just updated.
ADD_ALL = ("anthropic",)


def rates(cost):
    """models.dev cost block -> our fields; None without input and output."""
    if not isinstance(cost, dict) or "input" not in cost or "output" not in cost:
        return None
    return {f: cost.get(f, 0) for f in FIELDS}


def main():
    path = sys.argv[1] if len(sys.argv) > 1 else "prices.json"
    with open(path) as f:
        prices = json.load(f)
    request = urllib.request.Request(SOURCE, headers={"User-Agent": "agent-tui-prices"})
    with urllib.request.urlopen(request, timeout=30) as response:
        catalog = json.load(response)

    models = prices["models"]
    changes = []

    for name, entry in sorted(models.items()):
        provider = catalog.get(entry.get("provider", ""), {})
        new = rates(provider.get("models", {}).get(name, {}).get("cost"))
        if new is None:
            continue
        old = {f: entry.get(f, 0) for f in FIELDS}
        if new != old:
            diff = ", ".join(f"{f} {old[f]} → {new[f]}" for f in FIELDS if old[f] != new[f])
            changes.append(f"- `{name}`: {diff}")
            entry.update(new)

    for provider_id in ADD_ALL:
        for name, model in sorted(catalog.get(provider_id, {}).get("models", {}).items()):
            new = rates(model.get("cost"))
            # A dated snapshot (`-20251001`) is looked up as its base model.
            dated = name.rsplit("-", 1)[-1]
            if name in models or new is None or (len(dated) == 8 and dated.isdigit()):
                continue
            models[name] = {"provider": provider_id, **new}
            changes.append(f"- `{name}` added ({provider_id}): " + ", ".join(f"{f} {new[f]}" for f in FIELDS))

    if not changes:
        return
    prices["updated"] = datetime.date.today().isoformat()
    prices["models"] = dict(sorted(models.items()))
    with open(path, "w") as f:
        json.dump(prices, f, indent=2, ensure_ascii=False)
        f.write("\n")
    print(f"Prices from [models.dev]({SOURCE}), USD per million tokens.\n")
    print("\n".join(changes))


if __name__ == "__main__":
    main()
