# Avatar Part Proportions — Quick Reference

Use these baseline ratios when authoring standing illustrations and separated 2D avatar parts, then verify alignment and proportions visually on generated candidates.

## Figure / Frame
- **Half-body avatar:** canvas **1024 × 1536** portrait, cropped around the waist, solid white background (`#ffffff`); head height **~45% of frame height**, face from chin to hairline ~30–34%. This frame-height head target applies to waist-up framing only.
- **Full-body standing illustration:** portrait **2:3**, full figure from top of hair to soles inside the frame, centered, neutral A-pose with arms slightly away and relaxed hands; **~6–6.5 heads tall** (head ≈ 1/6.5 of figure height). Keep eye/neck/hair ratios relative to face/head; do not apply the 45%-of-frame rule to full-body prompts.
- Visible neck length: **~0.18 × head height**; neck width: **~0.60 × face width**.
- Hair silhouette width: **~1.45 × head width**; main line color example `#241d2c`; sclera `#f6f2f4` (off-white rather than pure white).
- Eye (male-leaning character): height **~17% of face height**, single-eye width **~23% of face width**, horizontal almond shape, thin upper-lid line, visible straight brows.
- Eye (female-leaning character): height **~25% of face height**, width **~22% of face width**.

## Eye Layers / Internal Ratios
From back to front: eye-socket skin → eye white → iris base → iris gradient → iris radial texture → pupil → lower iris glow → upper-lid cast shadow (covers top 1/3 of iris) → secondary highlight → primary highlight → upper lid/lashes → lower lid/lashes.
- Iris diameter / eye width: **~58%**
- Pupil diameter / iris diameter: **~38%**
- Outer iris ring width / iris diameter: **~6%**
- Primary highlight / iris diameter: **~18%** (upper-left); secondary highlight **~7%**; offset L/R highlights slightly to avoid mirror symmetry.

## Required Part Stack (front to back)
`50_bangs` → `40_glasses` → `35_lid_lower_L/R` → `30_lid_upper_L/R` → `25_iris_L/R` → `20_eye_white_L/R` → `10_face_bare` → `00_body`.
- Only `30_lid_upper_*` moves for a standard blink (vertical translation); bangs and glasses remain unbound.
- `10_face_bare` contains no eyes, lashes, glasses, or front hair; it must be one continuous skin layer.
- `30_lid_upper_*` contains no bangs or glasses pixels and should be an isolated alpha PNG.

## Image-Edit Prompt Patterns (keep original as reference)
- `face_bare`: "Same character, same framing and coloring; completely remove both eyes, lashes and glasses; leave closed-lid skin continuous with surrounding shading; do not draw bangs or glasses; preserve brow/nose/mouth/ears/outfit and line weight."
- `bangs`: "Only this character's front hair on a white background; no face, body, or glasses; preserve original line art and colors."
- `glasses`: "Only this character's glasses on a white background; transparent lenses; preserve frame lines and reflections."
- `lid_upper`: "Only the upper eyelid/upper lashes and their shadow as an isolated alpha layer in the same canvas position; exclude hair and glasses pixels."

Pass the original illustration with every edit request, then check alignment, layer isolation, and blink reconstruction before rigging.
