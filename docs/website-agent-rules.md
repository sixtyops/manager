# Website agent rules

Follow [AGENTS.md](../AGENTS.md) first. Apply these rules to `website/**`.

## Deploy boundary

- Keep `website/` free of `AGENTS.md` files.
- Any push to `main` under `website/**` triggers `.github/workflows/deploy-website.yml` and syncs files in `website/` to production S3.
- Read [website/DEPLOY.md](../website/DEPLOY.md) for site structure. Never run production website deploys from worker sessions.

## Priority

- Prioritize Manager system functionality under [north-star.md](north-star.md) and [one-right-way.md](one-right-way.md).
- Defer website work while system priorities need attention.

## UI, copy, and checks

- Before editing pages or copy, read [UI_STYLE_GUIDE.md](../UI_STYLE_GUIDE.md), [ui-principles.md](ui-principles.md), and [.claude/skills/frontend-design/SKILL.md](../.claude/skills/frontend-design/SKILL.md).
- Follow [Writing and style](../AGENTS.md#writing-and-style) and [UI work and skills](../AGENTS.md#ui-work-and-skills). Distinguish shipped behavior from targets.
- Check keyboard access, visible focus, clear labels, color-independent status, responsive layout, and reduced motion.
- Fable reviewers use [UI review checks](https://github.com/isolson/agentic-processes/blob/master/docs/ui-review-checks.md) for web UI mockups and pages.
- Run offline website tests (`tests/test_website_disclosures.py` and `tests/test_website_contrast.py`) under [tests/AGENTS.md](../tests/AGENTS.md).
