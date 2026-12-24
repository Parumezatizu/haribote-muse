---
name: live2d-avatar-production
description: "Build Live2D avatars from reference art: parts, ratios, rig."
version: 1.0.0
author: Hermes Agent
license: MIT
metadata:
  hermes:
    tags: [live2d, vtuber, avatar, illustration, parts, openrig, fuwarig]
    related_skills: [claude-design]
---

# Live2D Avatar Production

## When to Use
Use this when the user wants to turn a reference/standing illustration into a Live2D-style avatar, produce avatar part assets (目パチ・口パク・レイヤー), or consult part-size/proportion specs.

## Design gate (V体 presence)
When generating or approving a reference illustration, require unmistakable VTuber/streamer presence, not a casual person in everyday clothes. The user rejected a plain bob + oversized cardigan design outright. Require:
- bold recognizable silhouette: layered/voluminous hair about 1.5–1.8× head width, face-framing locks, readable at 100 px
- one vivid accent colour (e.g. gradient hair tips, eyes, trim, or strap), strong dark-light contrast, detail concentrated in hair/face/upper body
- modern staged outfit (cropped structured jacket, graphic/ribbed top, high-waisted bottoms, etc.); keep the lower half clean for rigging
- never put "simple" in the image prompt; state negatives explicitly (no plain bob, no plain oversized cardigan, no officewear, no dull gray-only palette)

## Procedure
1. **Qualify the source illustration.** The model pipeline expects **one clean standing illustration**: full or half body, front-facing, minimal occlusion, removable/solid background, owned or self-generated art. Concept art, sheets, or rough sketches must first be turned into a finished standing illustration. Never use existing VTuber screenshots as generation references (design imitation risk); use them only for aggregate measurements.
2. **Load the local specs before generating anything.** Source-of-truth files live under `~/project/projects/apps/live2d/`:
   - `docs/16_layer_spec.md` — required layers, z-order, isolation rules, style prompts.
   - `research/01_vtuber_design_research.md` — frame/figure/hair proportions and male-vs-female eye differences.
   - `research/02_eye_design.md` — iris/pupil/highlight internal ratios and 12-layer eye anatomy.
   - `docs/09_anatomy.md` — latest user-corrected head/neck/shoulder targets; it wins over older conflicting body targets in other docs.
   A condensed quick-reference is in `references/part-proportions.md`.
3. **Generate separated parts, not one composite.** Produce `00_body`, `10_face_bare` (no eyes, lashes, glasses, or bangs), `20_eye_white_L/R`, `25_iris_L/R`, `30_lid_upper_L/R`, `35_lid_lower_L/R`, `40_glasses`, `50_bangs`. Always pass the original illustration as the image-edit reference so character identity, framing and line style stay consistent. Only upper eyelids move in a blink; bangs and glasses never bind.
4. **Run the fuwarig modeling pipeline for a standing picture.** `modeling-agent` prepares/upscales the illustration, plans parts, fills hidden areas with image AI, builds and checks the layered PSD, and can drive the user's Cubism Editor for the final model. Use its CLI/MCP flow (`modeling-agent stand polish/prepare`, `parts_step`, `guide`) and validate the exported PSD before approval. It requires a valid license/configuration and image-AI provider key.
5. **Compile to OpenRig `.rig` when needed.** On this host `~/project/openrig/target/release/openrig-convert` provides:
   - `from-fuwarig <work_dir> <out.rig>` — from a fuwarig work directory.
   - `from-psd <in.psd> <out.rig>` — from a layered PSD.
   - `build-spec <rig.json> <out.rig>` — from a directed rig spec.
   - `probe`, `render`, `sheet`, `review-pack`/`review-decide` for pose checks and approval packets; `serve`/`studio` for local preview.
   OpenRig does **not** ingest a raw PNG/JPG reference image; a reference image must first pass through fuwarig or become a layered PSD/rig.json.
6. **Preview and report honestly.** Check rest pose, face crops, blink/eye layers and part separation before delivery. State the limits: one front view only, hidden regions are AI-inferred, side/back poses are weak, and eye/mouth variants must exist as separate assets.

## OpenRig project direction
- Pipeline boundary: run fuwarig only through the stages that do not require Live2D terms (standing art → parts → layered PSD/design JSON), then hand its artifacts to OpenRig (`~/project/openrig`, `.rig` v0.1) for rig and motion work.
- Architecture: one shared editing core feeding both an AI-facing CLI/MCP and a human Studio GUI; target the human editor at Cubism-Editor-level adjustment so generated motions can be tuned by hand. Approval is one workflow inside Studio, not the whole editor.
- Out of scope until the generation pipeline works end-to-end: streaming viewer, real-time tracking, OBS integration. Do not plan or build those first.
- Avatar look: reject muted, plain everyday outfits (plain bob + plain cardigan reads as “not a VTuber”); use a strong identifiable hair silhouette, at least one clear accent colour, and modern streamer costume language.

## Pitfalls
- Do not promise that a raw reference picture alone becomes a model: the minimum inputs are a proper standing illustration plus part generation, or a layered PSD/work directory.
- When body ratios conflict across documents, use `docs/09_anatomy.md`'s latest correction: no shoulder-width cap, visible neck ≈ 0.18 × head height, neck thickness ≈ 0.60 × face width. The `head ≈ 45% of frame height` figure assumes a **waist-up half-body avatar**; for a **full-body standing illustration** prompt about **6–6.5 heads tall** (head ≈ 1/6.5 of figure height) instead, and keep eye/hair/neck ratios relative to face/head. Keep `research/01` for frame/eye/hair proportions.
- Sclera must not be pure white (`#f6f2f4`), and do not enclose every feature in thick black: the darkest values belong to pupil, upper lash and iris shadow. Follow `02_eye_design.md` ratios.
- Do not merge bangs/glasses into eyelid layers or paint eyes into `face_bare`; layer checks (`scripts/layer_check.py`) and blink renders catch these mistakes.
