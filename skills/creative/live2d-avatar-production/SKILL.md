---
name: live2d-avatar-production
description: "Build Live2D-style 2D avatars from reference art: part separation, proportions, and rigging handoff."
version: 1.0.0
author: Hermes Agent
license: MIT
metadata:
  hermes:
    tags: [live2d, vtuber, avatar, illustration, parts, rigging]
---

# Live2D Avatar Production

## When to Use
Use this skill when turning a standing illustration into a Live2D-style 2D avatar, preparing separated part assets (blink, lip-sync, hair/accessory layers), or checking standard part-proportion guidelines.

## Design Guidelines
When generating or reviewing a reference illustration intended for a streaming avatar:
- Aim for a distinct silhouette: layered hair roughly 1.45–1.8× head width with clear face-framing locks that remain readable at small sizes (e.g. 100 px).
- Use clear value contrast and at least one accent color (hair tips, eyes, trim, or accessory), concentrating detail in the hair, face, and upper body.
- Keep the lower half of the outfit relatively clean to simplify deformation and rigging.
- Avoid vague prompts such as "simple"; specify desired silhouette, outfit structure, and color palette explicitly.

## Procedure
1. **Qualify the source illustration.** The pipeline expects **one clean standing illustration**: full or half body, front-facing, minimal occlusion, removable/solid background, and owned or self-generated artwork. Concept sheets or rough sketches should first be converted into a finished standing illustration. Do not use existing creators' screenshots as direct generation references; use references only for aggregate proportion checks.
2. **Consult proportion and layer specs.** Use `references/part-proportions.md` (and any project-local layer or anatomy specifications, if present) before generating assets.
3. **Generate separated parts, not a single composite.** Produce isolated layers in back-to-front order:
   `00_body`, `10_face_bare` (no eyes, lashes, glasses, or bangs), `20_eye_white_L/R`, `25_iris_L/R`, `30_lid_upper_L/R`, `35_lid_lower_L/R`, `40_glasses` (if worn), `50_bangs`.
   Pass the original standing illustration as the edit reference for every part so character identity, framing, and line weight stay consistent. Only upper eyelids should move during a blink; bangs and glasses remain unbound.
4. **Build and validate a layered PSD.** Assemble the separated layers into a layered PSD (manually or via an automated part-separation / PSD-assembly tool) and verify layer order, alpha cleanliness, and hidden-area infill before rigging.
5. **Hand off to the rigging tool.** Export the validated layered PSD (or tool-specific rig specification) to the target 2D rigging software (such as Live2D Cubism Editor or another PSD-compatible 2D rigging pipeline). Raw flat PNG/JPG images must go through part separation into a layered PSD before rigging.
6. **Preview and report limits accurately.** Verify rest pose, face crops, blink/eye layers, and part isolation before delivery. Note inherent constraints of single-view workflows: front-facing basis only, AI-inferred occluded regions, limited side/back angles, and separate asset requirements for additional eye/mouth expressions.

## Pitfalls
- A raw single-layer illustration cannot be rigged directly; it requires part separation into isolated layers or a layered PSD first.
- Keep framing rules distinct: the `head ≈ 45% of frame height` ratio applies only to **waist-up half-body avatars**; for **full-body standing illustrations**, target roughly **6–6.5 heads tall** while keeping eye, neck, and hair ratios relative to the head/face.
- Avoid pure white (`#ffffff`) for sclera (use an off-white such as `#f6f2f4`), and reserve the darkest values for the pupil, upper lash line, and iris shadow rather than heavy black outlines everywhere.
- Never merge bangs or glasses into eyelid layers, and never paint eyes onto `10_face_bare`. Verify alignment and blink separation visually before rigging.
