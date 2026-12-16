# Event Versioning Strategy

This document is the top-level guide for how SO4-Markets contract events are versioned
and how indexers should handle schema evolution across all subsystems.

For CLOB-specific ordering and fill-event schemas see:
- [`docs/clob-event-versioning.md`](clob-event-versioning.md) — version field, ordering guarantees, migration periods
- [`docs/clob-order-lifecycle-events.md`](clob-order-lifecycle-events.md) — full lifecycle event catalog
- [`docs/clob-fill-event-schema.md`](clob-fill-event-schema.md) — fill event schema reference

---

## 1. Encoding

Events are published via `events().publish()` using Soroban's native XDR encoding.
Every event consists of:

| Part | Type | Description |
|------|------|-------------|
| Contract ID | `Address` | Emitting contract |
| Topics | `Vec<Val>` | First element is the event-type `Symbol`; remaining elements are discriminators |
| Data | `Val` | Usually a `Map<Symbol, Val>` of named fields |

## 2. Schema Version Field

All events include an `event_version: u32` field in the data map.
The current version is **1**.  Absent `event_version` implies version **0** (pre-2.0.0 legacy).

```
data: {
  "event_version": u32,
  // ... event-specific fields
}
```

## 3. Change Classification

### Backward-Compatible (no version bump required)
- Adding a new **optional** field to the data map
- Adding a new event type (new topic symbol)
- Widening a numeric type to a strict superset (e.g. `u32 → u64`)

### Breaking (must increment `event_version`)
- Removing or renaming a field
- Changing a field's type incompatibly
- Reordering topic elements
- Renaming the event-type symbol

## 4. Deprecation Policy

1. Breaking changes are announced in release notes **at least one full release** before they take effect.
2. During the transition release, both old and new schemas are emitted.  
   The old emission carries `"deprecated": true` in its data map.
3. The old emission is removed in the following release.

## 5. Indexer Guidance

Indexers **must**:
- Read `event_version` before deserializing event-specific fields.
- Tolerate unknown fields (ignore extras rather than erroring).
- Tolerate unknown event types (log and skip rather than crashing).

Recommended pattern:

```typescript
function decodeEvent(topicSymbol: string, data: ScVal) {
  const v = getField(data, "event_version") ?? 0;
  const decoder = DECODERS[topicSymbol]?.[v];
  if (!decoder) {
    console.warn(`Unknown event ${topicSymbol} v${v} — skipping`);
    return null;
  }
  return decoder(data);
}
```

## 6. Version History

| `event_version` | Introduced | Notes |
|----------------|------------|-------|
| 0 | < 2.0.0 | Legacy; no version field present |
| 1 | 2.0.0 | `event_version` field added; all pre-2.0 fields preserved |

Future changes will be documented here and in the release changelog before deployment.
