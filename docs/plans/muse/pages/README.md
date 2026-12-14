# Pages, files, web and media: 20 packages

The number is the name, not the order. Order and what can run side by side:

| Step | Packages | Can start when |
|---|---|---|
| 1 | PAG-5, PAG-1 | PAG-5: the owner has said yes to the Node helper · PAG-1: T6, T3, MEM-1 |
| 2 | PAG-2 after PAG-1 · PAG-4 · PAG-12 | PAG-4: MEM-1 · PAG-12: PAG-5, CON-3 |
| 3 | PAG-3, PAG-7 after PAG-2 · PAG-6, PAG-19 after PAG-4 · PAG-13 after PAG-12 | PAG-13, PAG-19: TOOL-1 · PAG-3 and PAG-7 both edit `pages_pg/mod.rs`: one after the other |
| any | PAG-20 | TOOL-1, TOOL-2 |
| 4 | PAG-9 after PAG-3 · PAG-15 after PAG-13 · PAG-18 after PAG-19 | PAG-18: TOOL-2, computer file tools |
| 5 | PAG-8, PAG-10, PAG-11 (one after the other) · PAG-14 · PAG-16 | see each package |
| 6 | PAG-17 after PAG-16 | T5 |

## Packages

| Id | Package | Grade | New lines | Depends on |
|---|---|---|---|---|
| [PAG-1](PAG-1-pages-list-rename-pin-remove.md) | Pages: list, rename, pin, remove; mount of the area | A | 900 | T6, T3, MEM-1 |
| [PAG-2](PAG-2-page-detail-and-share-link.md) | Page in full, visibility, public share link | C | 900 | PAG-1 |
| [PAG-3](PAG-3-page-review-and-people.md) | People with access, comments, saved values | C | 1,100 | PAG-1, PAG-2 |
| [PAG-4](PAG-4-artifact-upload-download-and-rows.md) | File routes, rows as in TypeScript | B | 1,100 | T6, MEM-1 |
| [PAG-5](PAG-5-render-helper.md) | Render helper (page compile, pictures, plots, readable text) | B | 1,250 | owner's decision |
| [PAG-6](PAG-6-mark-up-a-picture.md) | Marks on a picture | B | 250 | PAG-4, PAG-5 |
| [PAG-7](PAG-7-page-web-app-and-scripts.md) | Manifest, icons, scripts of the viewer | B | 400 | PAG-1, PAG-2, PAG-5 |
| [PAG-8](PAG-8-page-revision-by-the-bot.md) | Comment → new version by the bot's model | C | 1,050 | PAG-3, PAG-5, MTG-1, MOD-1, MOD-13, ACC-7 |
| [PAG-9](PAG-9-installed-page-apps.md) | Installed page apps and their API | C | 1,000 | PAG-1 to PAG-3, MEM-1 |
| [PAG-10](PAG-10-ask-from-a-page.md) | A page asks its bot | B | 500 | PAG-9, T5, ACC-7 |
| [PAG-11](PAG-11-live-page-sources.md) | Live values on a page | C | 650 | PAG-3, PAG-5, PAG-9, CON-7, connected apps, ACC-5, TOOL-36 |
| [PAG-12](PAG-12-web-search-and-fetch-library.md) | Safe web client, search services, fallbacks | B | 1,200 | PAG-5, CON-3 |
| [PAG-13](PAG-13-web-tools-and-site-icons.md) | `web_search`, `web_fetch`, site icons | B | 600 | PAG-12, PAG-5, TOOL-1, TOOL-36 |
| [PAG-14](PAG-14-save-page-tool.md) | Tool `save_page`, page pictures, approval of shared pages | C | 1,350 | PAG-1, PAG-2, PAG-5, PAG-12, PAG-19, MEM-1, TOOL-1, TOOL-2, TOOL-5, TOOL-36, CON-7 |
| [PAG-15](PAG-15-media-providers.md) | Image and video services | B | 900 | PAG-12, PAG-13 |
| [PAG-16](PAG-16-image-and-video-tools.md) | `generate_image`, `generate_video`, price and charge | C | 1,200 | PAG-5, PAG-15, PAG-19, TOOL-1, TOOL-2, BIL-3, BIL-14, ACC-7, MOD-3, MOD-4, MOD-19 |
| [PAG-17](PAG-17-video-delivery-job.md) | Finished videos, recovery, follow-up turn | C | 450 | PAG-16, TOOL-13, T5 |
| [PAG-18](PAG-18-render-plot-tool.md) | Tool `render_plot` | B | 450 | PAG-5, PAG-19, TOOL-1, TOOL-2, computer file tools |
| [PAG-19](PAG-19-files-made-by-a-run.md) | File store for the worker, file to a chat | B | 450 | PAG-4, TOOL-1 |
| [PAG-20](PAG-20-show-products-tool.md) | Tool `show_products` | B | 300 | TOOL-1, TOOL-2 |

1 × A, 11 × B, 8 × C. Every C package names the tests that Ari or Opus writes before its run.

## Everything in scope

| Name | Where |
|---|---|
| `pages/list`, `rename`, `pin`, `remove` | PAG-1 |
| `pages/get`, `setVisibility` | PAG-2 |
| `pages/ask` | PAG-10 |
| `pages/readSource`, `followSource` | PAG-11 |
| `pageReviews/list`, `get`, `grants`, `grant`, `revoke`, `comments`, `comment`, `resolve`, `image`, `saveState` | PAG-3 |
| `pageReviews/askRevision`, `draft`, `publish` | PAG-8 |
| `pageApps/install`, `remove` | PAG-9 |
| `artifacts/create`, `listSpace`, `remove`, the missing-file answer of `get` and `getById` | PAG-4 |
| `artifacts/list`, `listVersions` | already work on PostgreSQL |
| `artifacts/markUp` | PAG-6 |
| `links/favicon` | PAG-13 |
| Shared page and its pictures (2 routes, `shared-pages.ts`) | PAG-2 |
| `POST /api/artifacts`, `GET /api/artifacts/{id}` | PAG-4 |
| `app.webmanifest`, `app-icon/{file}` of a page; 3 script files (`script-assets.ts`) | PAG-7 |
| `/api/v1/page-app`: `GET`, `DELETE`, `GET images/{id}`, `PUT state`, `PUT abilities`, `GET changes` | PAG-9 |
| `/api/v1/page-app/ask` | PAG-10 |
| `/api/v1/page-app/source`, `source/follow` | PAG-11 |
| Jobs `page.revise` · `page.app-unused` · `media.poll` | PAG-8 · PAG-9 · PAG-17 |
| Tools `web_search`, `web_fetch` · `save_page` · `generate_image`, `generate_video` · `render_plot` · `show_products` | PAG-13 · PAG-14 · PAG-16 · PAG-18 · PAG-20 |
| Page compile, page check, guide, abilities | PAG-5; abilities are stored by PAG-8, PAG-14 and confirmed in PAG-9 |

## Sidebar pins and the split of the shared store

- `pins/list`, `pin`, `unpin`, `reorder` belong to this area. Their package is already written in full as **MEM-1** (grade A, with the signal helper `space_changes`). It is used under that name, because many packages depend on it; there is no second one here. Run it before PAG-1.
- `bins/api/src/artifacts_pg.rs` sends `pins/*` and `collections/*` to the in-memory `Artifacts2Store` today. Order of the split: **MEM-1** takes out the four pin routes, **MEM-2** the ten collection routes; whichever is last removes the field `fallback` and corrects the header. PAG-4, PAG-6 and PAG-19 edit only the `artifacts/*` part of that file, after MEM-1; run them and MEM-2 one after the other.

## What already works

`artifacts/get`, `getById`, `list`, `listVersions` in `bins/api/src/artifacts_pg.rs`, the encrypted file format, and for the in-memory mode all 24 page names (`bins/api/src/rpc_pages2.rs`): its pure functions are reused, its state is not.

## Handed over

| What | To |
|---|---|
| `collections/*` | memory plan, MEM-2 |
| `calendar/*` | meetings plan (MTG-2, MTG-7, MTG-8, MTG-10) |
| `attach_file`, `read_file`, `write_file`, `list_files`; step screenshots | tools plan (`attach_file` uses PAG-19, pictures for a model use PAG-13) |
| `service_call` | connections plan |
| `models.media*`: list and choice of image and video models | MOD-19; uses PAG-15's lists |
| Media balance shown in Billing | BIL-10 |
| Consent for a service | ACC-7 |
| HTML of incoming mail to text | messaging plan; operation `mail_text` of PAG-5 |
| Pages in an account import | account plan; uses `check_page` of PAG-5 |

## Planned by nobody

- **Storage in S3 or Azure.** A server that uses it today has `object:` keys in `storageKey`; with the local store they answer "missing file". It must be decided before such a server changes to Rust.
- **Outgoing proxy that checks addresses** (`packages/adapters/src/network/proxy-dispatcher.ts`), see PAG-12.
