# tideseal-core

Pure-Rust math for TIDESEAL ($TSEA): TickMath port, Bootstrap config generator, founder pool schedule helpers (tokenomics S5-flex), BP1 burn math, and BurnEngine mean-tick/quote math.

## License: GPL-2.0-or-later

This crate is licensed under **GPL-2.0-or-later** (`SPDX-License-Identifier: GPL-2.0-or-later`), not the MIT default used by the other crates in this workspace.

Reason: `tick_to_sqrt_x96` in `src/lib.rs` (with the `TICK_MATH_MAGIC` constants and the quote helpers built on it) is a Rust port of `TickMath.getSqrtRatioAtTick` from Uniswap v3-core, which is licensed GPL-2.0-or-later. Keeping the crate MIT-only while shipping that port would misstate the origin license. Founder-approved resolution D-09 (option 3A) is to license this crate under GPL-2.0-or-later and keep the attribution explicit.

- Full license text: `LICENSE` in this directory (GNU GPL version 2; "or later" per the SPDX identifier and the GPL's "any later version" terms).
- Upstream: Uniswap v3-core `contracts/libraries/TickMath.sol`, Copyright (C) Uniswap Labs / Uniswap contributors, GPL-2.0-or-later.

## Redistribution implications (not legal advice)

- Source redistribution of this crate must keep the GPL-2.0-or-later license, copyright/attribution notices and corresponding source, and must not add restrictions on GPL rights.
- Binaries that statically link this crate (`tideseal` CLI and `tideseal-keeper`) are combined works: distributing those binaries triggers GPL-2.0-or-later obligations for the combined binary (corresponding source and license notices for the GPL-covered parts). The MIT license listed for those crates covers only their own source, not the linked `tideseal-core`.
- Internal use, modification, or private deployment without distribution does not trigger GPL distribution duties.
- If GPL-2.0-or-later is not acceptable for a planned redistribution, the alternative is to replace the port in `tick_to_sqrt_x96` with an independently licensed implementation, then re-evaluate this crate's license.
- This note is an engineering summary, not legal advice; consult counsel before a commercial distribution.

## S5-flex schedule helpers

Allocation (founder decision, 31 Dec 2026): 1,000,000,000 total supply = 96% LP (960,000,000) + 4% founder pool (40,000,000) = 0.5% Redeem (5,000,000 TSEA) + 3.5% Commitment (35,000,000 TSEA).

- Redeem: 5,000,000 TSEA bucket; exercise window months 13..=60 (m60 final); cumulative eligibility `0` for m<=12, `floor(5,000,000e18*(m-12)/48)` for m13..59, full 5,000,000 TSEA from m60; unused eligibility carries forward; after m60 remaining Redeem is burnable and Commitment is unaffected.
- Redeem tranche vesting: for an exercise at month `e`, `V(k)` with `k = m - e`: 0 for k<=12, `k-12` for k=13..59, 48 for k>=60; entitlement is `sum floor(tranche_amount * V(k) / 48)` over same-month-merged tranches.
- Commitment: 35,000,000 TSEA bucket; 36-month cliff; monthly tranches at months 37..96 with `floor(remaining / (97 - m))`, fully vested at m96; claimable and transferable from month 37.
- Redeem cost at the example strike (108,751,725,172 wei per whole TSEA): 5,000,000 TSEA costs 0.54375862586 BNB; BP1 is unchanged.
