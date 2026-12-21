    const parseCopyTarget = (spec, label) => {
      if (typeof spec === "string") {
        const trimmed = spec.trim();
        if (!trimmed) {
          throw new TypeError(`copy ${label} must be non-empty`);
        }
        const colon = trimmed.indexOf(":");
        if (colon > 1 && !trimmed.startsWith("/") && !trimmed.startsWith(".")) {
          const hand = trimmed.slice(0, colon);
          const path = trimmed.slice(colon + 1);
          if (path && /^[A-Za-z0-9._-]+$/.test(hand)) {
            return { hand, path };
          }
        }
        return { hand: null, path: trimmed };
      }
      if (spec && typeof spec === "object" && typeof spec.path === "string" && spec.path.trim()) {
        return {
          hand: typeof spec.hand === "string" && spec.hand.trim() ? spec.hand.trim() : null,
          path: spec.path,
        };
      }
      throw new TypeError(`copy ${label} must be "path", "hand:path", or { hand?, path }`);
    };
    const copy = (from, to) => {
      let src;
      let dst;
      if (to === undefined && from && typeof from === "object" && ("from" in from || "to" in from)) {
        src = parseCopyTarget(from.from, "from");
        dst = parseCopyTarget(from.to, "to");
      } else {
        src = parseCopyTarget(from, "from");
        dst = parseCopyTarget(to, "to");
      }
      return globalThis.tools.__nanocode_copy({
        from_hand: src.hand,
        from_path: src.path,
        to_hand: dst.hand,
        to_path: dst.path,
      });
    };
