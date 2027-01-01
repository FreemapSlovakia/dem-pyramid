# Terrain service API

Analysis over the elevation pyramid: a rendered panorama with the peaks visible
from it, a viewshed overlay, sunrise and sunset over the terrain, and lookups of
single peaks and saddles.

```
POST /panorama              Content-Type: application/json
POST /viewshed              Content-Type: application/json
GET  /sun                   sunrise and sunset over the terrain
POST /sun/route             the sun and the skyline under it along a route
GET  /progress/{token}      a render's progress, server-sent events
GET  /peak/{osm_id}         GeoJSON
GET  /peak/{osm_id}/route   GeoJSON
GET  /saddle/{osm_id}       GeoJSON
GET  /health                -> "ok"
```

## Where it runs

`dem-pyramid serve` on fm6, bound to `127.0.0.1:3100`, and published at
`https://terrain.freemap.sk` by the nginx vhost in `deploy/`.

**Clients call it directly.** It takes no authentication: the service is
deliberately policy-free, its limits bounding how much work one request can
demand, not who may demand it. What holds an account to its tier is the client
— freemap-v3-react asks a free account for the free quality. The vhost rate-
limits per IP, answers CORS only for the Freemap web origins (a native app,
sending no `Origin`, is unaffected), and forces queue priority to 0; a higher
priority must come over loopback (see [Queueing and
cancellation](#queueing-and-cancellation)).

Renders are serialised server-side (one at a time by default), so a client
should expect to queue.

## Request

All fields except `lon` and `lat` are optional.

| field | type | default | meaning |
|---|---|---|---|
| `lon`, `lat` | number | — | viewpoint, WGS84 degrees |
| `az` | number | `0` | azimuth of the **left edge**, degrees clockwise from north |
| `fov` | number | `360` | horizontal field of view, degrees (0.1–360) |
| `alt_min` | number | `-18` | bottom of frame, degrees below horizontal (−90–90) |
| `alt_max` | number | `12` | top of frame, degrees above horizontal (−90–90); must exceed `alt_min` |
| `step` | number | `0.05` | degrees per output pixel (minimum 0.005; the two caps below usually bind first) |
| `eye` | number | `1.7` | eye height above ground, metres |
| `eye_search_radius` | number | `10` | see [Viewpoint elevation](#viewpoint-elevation) (0–200) |
| `range` | number | `300000` | maximum distance considered, metres (1 000–400 000) |
| `supersample_x` | int | `9` | rays per output pixel horizontally (1–9) |
| `supersample_y` | int | `9` | sub-rows per output pixel vertically (1–9) |
| `depth` | bool | `false` | include the distance buffer |
| `depth_step` | int | `4` | depth quantisation, 1 or more; see [Depth](#depth) |
| `peaks` | bool | `true` | include peak labels |
| `max_peaks` | int | `0` | keep at most this many, in `peak_rank` order; 0 is no cap |
| `format` | string | `avif` | image encoding: `avif` or `png` |
| `quality` | int | `95` | AVIF quality, 1–100; PNG ignores it but still rejects values outside the range |
| `dither_strength` | number | `1.5` | 8-bit dither amplitude, levels (0–8); 0 disables |
| `ridge_strength` | number | `1` | multiplier on the silhouettes' alpha; 0 removes them, no upper bound |
| `ridge_width` | number | `1` | silhouette thickness in output pixels (0–20) |
| `ridge_color` | string | `#000000` | silhouette colour, `#rrggbb` or `#rgb` |
| `ground_color` | string | `#3a4a34` | near-terrain colour, before haze |
| `ground_gradient` | object | — | distance-to-colour ramp replacing the built-in haze; see [Ground gradient](#ground-gradient) |
| `depth_lift` | number | `0` | degrees of extra elevation at `range`, tapering to nothing at the eye (0–45); see [Depth lift](#depth-lift) |
| `peak_filter` | expression | — | which peaks come back at all; see [Filtering and ranking](#filtering-and-ranking) |
| `peak_rank` | expression | — | what `max_peaks` orders by, and the `rank` returned with each peak |

Image dimensions follow from the angles:

```
width  = round(fov / step)
height = round((alt_max - alt_min) / step)
```

Both must come out at least 1: a fov or an altitude band shorter than half a
`step` rounds the frame away entirely, which is a `400`.

Two caps bound a render, and a request over either is a `400` naming it:

```
width × height            ≤ 24 000 000   how big the answer is
width × supersample_x     ≤ 162 000      how long it takes
```

A 360° view at the default step is 7200 × 600. A narrow slice can be rendered
finer than a full turn, but the two caps pay out differently: the ray cap runs
with `fov/step`, so **halving the fov buys half the step**, while the pixel cap
runs with `fov/step²` and buys only a factor of √2. Against the pixel cap a
full turn over the default band stops at about `step 0.0212`, and a 180° slice
at about `step 0.0150`.

### What the parameters cost

Wall time follows the ray count, `width × supersample_x`, at roughly 0.4 ms
each: `supersample_x` multiplies the rays and is the main cost, and the pixel
count is only the size of the answer. A short vertical band therefore costs the
same as a tall one.

`supersample_y` costs no extra rays — it only changes buffer size — but is
needed for a different reason: where several ridges fall inside one output
pixel, only the nearest survives without it.

Measured on a 12-core machine, 360°, peaks and depth included:

| settings | wall |
|---|---|
| `step 0.1`, `supersample 3×3` | ~5 s |
| `step 0.05`, `supersample 3×3` | ~9 s |
| `step 0.05`, `supersample 9×9` | ~27 s |

A 60–120° viewport is proportionally cheaper. Peaks add roughly a second;
depth costs almost nothing.

#### What peaks cost, and what `max_peaks` does not

The peak pass scales with **candidates within `range`**, not with how many you
ask to keep. Everything expensive — reading each summit's elevation, answering
the two rays that bracket its bearing, and the dominance sweep — runs over the
whole candidate set, before `max_peaks` is looked at. On a 360° Ötztal view
with 52 728 candidates in range, peaks took the render from **11.4 s to 13.5 s**
(best of three, on a busy host): about 2 s, and that 2 s is the same whether
you keep 50 peaks or all 2631.

**`max_peaks` is a truncation before serialization and nothing else.** Raising
it costs the server no measurable time — only bytes:

| peaks returned | payload |
|---|---|
| 50 | 415 KB |
| 2000 | 1085 KB |
| 2631 (uncapped) | 1302 KB |

That is **~344 B per peak**, linear and consistent to 0.2% across the range
(`bytes ≈ 397 500 + 344·n` on that view). So a cap is a client-side bandwidth
decision, not a server-load one. The bytes go on full `f64` precision —
`"distance": 116483.52984247255`, `"ele": 3198.131752006181` — so if the
payload matters more than the resolution, say so and the numbers can be
rounded to something defensible (0.1 m, 6 decimal places of latitude) for
roughly a quarter off.

**`peak_filter` is not a load control either.** It is applied in the same
place as `max_peaks`, after every visible candidate has already had its
dominance measured, so tightening it returns no time — only fewer bytes. The
one parameter that genuinely reduces the peak work is `range`, because it
decides how many candidates exist at all; `peaks: false` removes it entirely.

Three things multiply the **wall-clock** figures above, and they compound:

- **A cold viewpoint is about twice a warm one** — 9.6 s against 4.9 s for the
  same request — because the pyramid blocks come off disk the first time.
- **Requests are serialised**, so a second one waits for the first: two
  overlapping requests measured 8.9 s and 14.9 s.
- **Other load on the host** stretches everything, since a render already uses
  nine of twelve cores.

So budget for several times the table under real conditions, and treat these as
a floor rather than a promise.

### Image format

AVIF by default, and by a wide margin: at the shipped defaults a 7200×600
render is **292 KB against 4.6 MB** as PNG. `format: "png"` is still there for
callers written before it.

> **The default changed, so a client that sends no `format` now receives AVIF**
> — and the `image` part's filename changes from `panorama.png` to
> `panorama.avif`. Read the part by its field name, `image`, not by filename,
> and it does not matter. If you need the old bytes, send `format: "png"`
> explicitly rather than relying on the default.

The reason PNG is so poor here is the sky dither. This renderer draws nothing
but smooth gradients, which PNG compresses beautifully — until a level of
noise lands on every pixel to stop the sky banding, and that noise is exactly
what PNG cannot pack. The same render was ~600 KB before dithering.

`quality` therefore matters more than it usually would, because it decides
whether the dither survives:

| setting | size | worst step in a soft sky |
|---|---|---|
| PNG | 3708 KB | 0.04 levels |
| q95, 8-bit | 125 KB | 1.12 — visible |
| q99, 8-bit | 358 KB | 0.63 |
| **q95, 10-bit** | **216 KB** | **0.28** — the default |
| q97, 10-bit | 411 KB | 0.19 |

Encoding is 10-bit even though the picture and your display are both 8-bit.
The headroom is for the encoder: its quantisation error then lands below what
8-bit output can show, and the decoder rounds back down. It beats spending the
same bytes on quality — q99 at 8 bits is larger than q95 at 10 and still steps
a full level.

Below q93 the encoder stops preserving the sky dither at all and the banding
comes back outright. That threshold moves with the picture, since rate
allocation gives a smooth frame fewer bits, so a plain sky is where the noise
goes first. Other codecs were measured and are worse: JPEG at q85 flattens 91
of 100 sky rows, and lossless AVIF is 2.5 MB — worse than lossless WebP.

Encoding costs about 3 seconds on a 25-second render. Depth is unaffected: it
travels as its own lossless part whatever the image format.

### Dithering

The sky is a very slow gradient — about one 8-bit level per twenty rows — so it
is dithered before quantisation, or it bands. `dither_strength` is the
amplitude in levels, and it is worth knowing why the default is not the
textbook 1:

| strength | longest flat run in the sky | image |
|---|---|---|
| 0 | 25 px | 216 KB |
| 1 | 18 px | 216 KB |
| **1.5** | **3 px** | **292 KB** |
| 2 | 2 px | 760 KB |

At 1, where the true value sits near a whole number the dither almost never
flips it, so the sky alternates between flat stretches and dithered ones —
banding that has been half-fixed rather than fixed. 1.5 is where that stops,
and where the size curve turns: noise is exactly what an image codec cannot
compress, so going further costs a great deal for one more pixel of flatness.

Set `0` to see the undithered gradient — useful for telling a dithering
problem apart from anything else in the picture.

### Styling

Four knobs, all optional, all defaulting to exactly what the renderer drew
before they existed — omit them and nothing changes. A fifth,
[`ground_gradient`](#ground-gradient), replaces `ground_color` and the haze
together and has a section of its own.

`ridge_strength` is a gain on the alpha of the silhouettes the renderer
strokes along ridge lines. It is a multiplier, not an opacity: the geometry
inks a near ridge at about 0.55 alpha and a distant one at 0.15, so `1` is
translucent already and there would be no way to draw a solid line if the
field stopped there.

| value | effect |
|---|---|
| `0` | no linework — plain shaded relief |
| `1` | default |
| ~1.8 | nearest ridges reach full ink |
| ~4 | mid-distance ridges solid, strokes start merging |
| ~6.7 | even the haziest distant ridges saturate |

There is no upper limit — alpha is clamped at composite time, so a large value
simply makes everything solid. Negative is rejected as meaningless: alpha is
clamped at zero too, so it would draw exactly what `0` draws.

`ridge_width` is thickness in **output pixels**, so a line looks the same
weight whatever `step` you render at — sub-rows are only how it is drawn.
It is independent of `ridge_strength`: the interior of a stroke inks at the
same alpha however wide it is, so widening thickens a line without darkening
it. Fractional values work, and antialias.

Unlike strength this one *is* bounded, to 20. Every stroke inks a band of
rows, so the cost of the pass grows with the width, and an unbounded value
would let one request paint the full column height for every edge it found.

`ridge_color` is what those strokes are drawn in. Black is the default and
reads as shading, since inking towards black is a plain multiply. A colour
near the ground makes ridges read as folds rather than outlines, and a light
ink on dark ground gives an engraved effect.

`ground_color` is near terrain before haze washes it towards the sky. Haze is
unchanged, so a warm ground still fades to the same blue with distance —
which is what keeps depth readable whatever colour you choose. It is ignored
when `ground_gradient` is given, which replaces the blend rather than feeding
it.

```jsonc
{ "ridge_strength": 0 }                        // shaded relief, no linework
{ "ridge_strength": 2.2, "ground_color": "#7a6a4a" }   // drawn, sandy
{ "ridge_color": "#2b1a10", "ground_color": "#d8cfc0" } // engraved
{ "ridge_width": 2.5, "ridge_strength": 3 }    // bold outlines, poster-like
{ "ridge_width": 0.5 }                         // hairlines for a big render
```

Both colours take `#rrggbb` or `#rgb`, with or without the `#`. A malformed
colour is a `400` naming the field, not a silently ignored parameter.

### Ground gradient

`ground_gradient` replaces the built-in `ground_color`-to-sky haze with a stop
list. Send neither and nothing changes.

```jsonc
{
  "ground_gradient": {
    "far_distance": "auto",
    "stops": [[0, "#2d3b1c"], [0.34, "#4f8f8a"], [0.6, "#7290c4"], [1, "sky"]]
  }
}
```

**Stop positions run 0 at the eye to 1 at `far_distance`**, not in metres. The
mapping is

```
s = 2d / (d + far_distance)
```

so `s = 1` lands exactly at `far_distance` — the palette is spent by the time
the terrain runs out — and `s = 0.5` at `far_distance / 3`, which gives the
foreground the compression a panorama wants. To place a stop at a distance you
have in mind, that inverts: 30 km of a 100 km scene is `s = 0.46`.

Positions must run 0 to 1 and must not go backwards. Two stops may share a
position, which is how you ask for a hard band edge. Before the first stop and
after the last the ramp holds, rather than extrapolating into colours you did
not write down — so a list that starts at 0.2 simply paints everything nearer
in its first colour.

A stop is `#rrggbb`, `#rgb`, or the literal `"sky"`, which means the sky colour
at that row. `"sky"` is what makes distant terrain fade into the horizon
instead of edging against it; it is not required, and ending on a fixed colour
gives the hard skyline a poster or engraving wants.

#### `far_distance`

Metres, or `"auto"` to measure the terrain actually in frame. It comes back in
[`meta`](#meta) either way.

`"auto"` runs a coarse pre-pass — one ray per sampled column, about two percent
of the render — records **how far each of those rays sees**, takes the 95th
percentile of that, and rounds up to a fixed ladder (1, 2, 3, 5, 7, 10, 15, 20,
30, 50, 70, 100, 150, 200, 300, 400 km). The ladder is there because the raw
measurement would recolour the whole picture, foreground included, every time a
far range slid into frame while panning. Rounding means the scale moves only
when the scene genuinely changes depth.

One value per **bearing**, not per pixel, and the difference is not academic:
near terrain fills far more of the frame than distant terrain does, so
averaging over pixels lets a wide field drown out the sector that can actually
see. A 360° view ringed by close hills measured 15 km per-pixel while one
eastward sector of it reached past 100 km.

**Send a number whenever more than one image has to agree.** Four 90° requests
stitched into a 360° each measure their own frame, and the seams then show as
colour steps; two viewpoints compared side by side get different scales, so the
same distance reads differently in each. The pattern is: render once with
`"auto"`, read `far_distance` out of `meta`, and send that number for the rest.
That round-trip always works — `"auto"` is capped at `range`, so it never hands
back a number the same request would then refuse.

Too small a value is not an error and does not clamp — it just spends the
palette early. `far_distance` 12 000 on a 150 km scene washes everything past a
few kilometres into the last stop, which is a usable fog effect and a
surprise if you meant to see those ridges.

#### `clip`

Default `false`. Set it and terrain beyond `far_distance` is not drawn at all,
rather than painted in the last stop's colour. It also makes the render
cheaper, since the marcher stops sooner. Peaks standing on clipped ground come
back `visible: false`, since a label over terrain the render declined to draw
would float in empty sky.

> **`clip` is ignored with `far_distance: "auto"`**, and the combination is
> accepted rather than rejected so an existing client keeps working — it simply
> does not clip.
>
> It used to clip, and that was a bug worth stating plainly: `"auto"` is a
> percentile, so it always sits *below* the farthest terrain in frame, and how
> far below depends on the composition of the picture rather than on anything
> in the request. A 360° panorama came back missing every hill between 15 km
> and 100 km. No choice of percentile fixes it — the statistic that makes a
> good colour scale is not the one that makes a safe render bound.

So clip only against a number you wrote down, where there is no surprise: it is
`range` for the marcher without also being `range` for `depth_lift`, which is
the one thing plain `range` cannot express. If you do not need that distinction,
use `range` and leave this alone.

#### Working with it

Most of a summit panorama's frame is near-field: from a 2645 m viewpoint the
bottom half of a −7°..2° frame is only 16–60 km, and the far ranges live in a
few rows against the horizon. So a gradient's effect concentrates near the
skyline unless something gives it vertical room — which is exactly what
[`depth_lift`](#depth-lift) does, and the two together are worth more than
either alone.

```jsonc
// closest to the old look, but the far ranges separate
{ "ground_gradient": { "stops": [[0, "#3a4a34"], [0.45, "#6f89a0"], [1, "sky"]] } }

// hand-drawn layering: warm near, violet far
{ "ground_gradient": { "stops": [[0, "#2f4020"], [0.25, "#4a6b4e"],
                                 [0.5, "#5f8298"], [0.75, "#8a92bd"], [1, "sky"]] } }

// hard horizon, no fade into sky
{ "ground_gradient": { "stops": [[0, "#2b3a1c"], [0.6, "#6d7f9c"], [1, "#b9a7c8"]] } }

// pinned, for stitching or comparison
{ "ground_gradient": { "far_distance": 150000,
                       "stops": [[0, "#2d3b1c"], [1, "sky"]] } }
```

At most 32 stops, and at least two. A malformed gradient is a `400` naming what
was wrong — including an unknown key, which is rejected here rather than
ignored as elsewhere in the request, because a misspelled `stops` would
otherwise render a silently ungradiented picture that reads as the feature not
working.

### Depth lift

A true panorama wastes its frame. From Kráľova hoľa the Low Tatra ridge four
kilometres off fills a third of the picture, while the High Tatras — higher,
and the reason anyone looks north — get a sliver above it. Distance compresses
everything towards the horizon, and the interesting part is all at distance.

`depth_lift` unfolds that. Terrain is raised in proportion to how far away it
is: nothing at the eye, the full amount at `range`, linear in between. Set it
to 3 with `range: 200000` and a range 100 km out rises 1.5°, one at 200 km
rises 3°, and the layers separate.

```jsonc
{ "depth_lift": 1.5, "alt_max": 13.5 }   // gentle; ranges begin to separate
{ "depth_lift": 3,   "alt_max": 15 }     // strong, drawn-panorama look
```

**It shows you things you cannot see.** This is not a display trick applied
after the fact — the lift raises the world, and what is hidden is decided in
the raised world, so a range lifted clear of the ridge in front of it becomes
visible. That is the point: it is what makes hand-drawn panoramas legible, and
without it the lift tears the picture apart (see below). But the result is no
longer a photograph, and anything built on "the user can see this from here"
has to account for it. Peaks brought into view this way come back with
`revealed: true` — see [Peaks](#peaks).

**`max_peaks` needs a `peak_filter` to stay honest.** Dominance is in metres,
so distant ranges outrank near hills — and revealed summits are distant by
construction, being the ones that were behind something. Under a lift they
sort to the top and a `max_peaks: 20` request can come back with twenty labels
naming nothing you can see, the near summits truncated away. Sending
`"peak_filter": ["==", ["get", "revealed"], 0]` drops them *before* the cap, so
the twenty slots go to summits genuinely in sight. Filtering on `revealed`
client-side cannot recover this: truncation has already happened, and you are
left with fewer labels than you asked for.

Three things to expect:

- **Raise `alt_max` by roughly `depth_lift`.** The horizon moves up by exactly
  that much, so far ridges climb out of an unchanged frame.
- **Pair it with a sensible `range`.** With a strong lift the topmost
  silhouette becomes *whatever is farthest*, and at 200 km the elevation angle
  is set almost entirely by curvature drop — the same in every direction. It
  draws as a dead-flat, fully hazed line across the sky. At `range: 100000`
  the same view layers cleanly instead.
- **It is free.** The marcher walks the same rays and reads the same samples
  either way — measured at 118 566 000 samples for `depth_lift` 0, 1.5 and 3
  alike, with the render times inside run-to-run noise. Only the arithmetic
  deciding where a sample lands changes.

There is no variant that lifts the picture while keeping true visibility. It
was built, and it does not work: the lift opens a vertical gap between a near
crest and the range behind it, the renderer has nothing to put in that gap but
a stretched copy of the far surface, and distant ranges come out as flat-topped
slabs with vertical sides — taller the more lift is asked for. The only honest
filling for that gap is the terrain genuinely behind the crest, which is what
the lift does now.

## Queueing and cancellation

**One render at a time.** A single render already saturates nine of twelve
cores, so overlapping them would trade latency for nothing. Requests queue.

**Priority, not FIFO.** Among requests *already waiting*, the one with the
highest priority goes next. There is no preemption: a request arriving at an
idle service starts immediately whatever its priority, and a render in progress
is never interrupted. With one render already occupying the slot, three
requests submitted anonymous → plus → premium were served premium → plus →
anonymous.

Priority comes from the **`X-Priority` header, not the request body**, and the
public vhost sets it to `0` unconditionally. A caller cannot promote itself;
only something reaching the service on loopback, having authenticated the user,
can raise it.

Waiting also counts: a waiter gains 0.2 priority per second, so it overtakes a
fresh request ten points above it after fifty seconds. Without that, a steady
trickle of premium requests would starve anonymous ones indefinitely.

**Queue depth is capped.** Beyond 32 waiting, the service returns `503` rather
than accepting work nobody will reach.

**Aborting the connection cancels the work.** Hang up — `AbortController`,
navigation, a closed tab — and the render stops within about a second, whether
it was queued or already running. Measured: 11.3 cores in use, 0.3 two seconds
after the client died, rather than grinding on for the remaining 24 s.

So **abort the previous request before issuing a new one**, or a user
reframing a view queues behind their own abandoned work.

But **debounce reframes too**. The public vhost rate-limits per IP, and while
the burst allowance is sized for the abort-and-resubmit pattern, a user
dragging continuously can still exhaust it and get `503` from nginx instead of
a render. Wait for the interaction to settle before submitting.

`X-Queue-Depth` on the response reports how many requests were ahead on
arrival, counting the one already rendering — so `0` genuinely means the
service was idle.

## Response

`multipart/form-data`, parseable directly with `Response.formData()`:

| part | filename | arrives as | contents |
|---|---|---|---|
| `meta` | — | string | JSON, see below |
| `image` | `panorama.avif` | `Blob` | RGB image, `width × height`; `panorama.png` when `format: "png"` |
| `depth` | `depth.bin.gz` | `Blob` | gzip, only when `depth: true` |

A part with a filename arrives as a `Blob`; one without arrives as a string.
That is why `meta` can be `JSON.parse`d directly.

### `meta`

```json
{
  "width": 1200, "height": 320,
  "eye_elevation": 2653.2,
  "az_start": 300, "fov": 60,
  "alt_min": -8, "alt_max": 8,
  "step_deg": 0.05,
  "peak_profile_step": 0.2,
  "far_distance": 150000,
  "samples": 26092800,
  "sources": [
    { "source": "sk",
      "attributions": [{ "name": "DMR 5.0: ÚGKK SR", "url": "https://..." }] },
    { "source": "gedtm30", "attributions": [ ... ] }
  ],
  "depth": {
    "encoding": "u16-le log, row delta-coded, gzip",
    "near_m": 10, "far_m": 400000, "step": 4, "sky": 0
  },
  "peaks": [ ... ]
}
```

`depth` is `null` unless requested. `eye_elevation` is metres above sea level,
already including `eye`. `peak_profile_step` reports the grid `dominance` was
measured on; it is fixed, and is here only so a client rendering a view twice
can assert the two agree rather than assume it.

`far_distance` is `null` unless you sent a `ground_gradient`, and reports where
its ramp ended up in metres. Read it when you sent `"auto"`: that measures
*this* frame, so it is the one thing about your own request you cannot work out
from what you sent — and pinning the number it returns is how several renders
are made to agree about colour. See [Ground gradient](#ground-gradient).

`sources` names the terrain models behind this view, most authoritative first.
`source` is the dataset, named after its directory in the elevation source list
without the number and spelled exactly as the directory is: `sk`, `es-29`,
`de_by`, `gedtm30`. `attributions` is what
to display for it — the credit line verbatim as the licence asks for it, plus a
URL where there is a page to link to. It is a list because one dataset can merge
several surveys, each with its own licence. **Credit these rather than the
whole catalogue**, and render what you are given rather than keeping a copy of
the licence text.

They are derived from the ground within range, not from the pixels: the
mosaic keeps no record of where a sample came from, so the sector is swept
and, at each sample, the dataset the mosaic takes that ground from is named —
the highest priority one with data there. A dataset lying under another, as
GEDTM30 does wherever national data exists, is named only where it answers.
Coverage is known to about a kilometre, and every dataset with data anywhere
in the swept sector is named, hidden from the viewpoint or not.

The credit lines are not this service's. They are read at startup from the
elevation API's own source list (`--elevation-sources`, default
`/fm/storage1/backend.freemap.sk-data/elevation-sources`) — one credit per
dataset, written once, and a dataset gained there is credited here without a
release. Serving refuses to start unless every source it serves is still in
that list with a credit.

### Peaks

Peaks pass through three stages, in this order:

1. **Filter** — `peak_filter` decides which come back at all.
2. **Order** — `peak_rank` computes a number per peak; they are sorted by it,
   descending, and it is returned as `rank`.
3. **Cut** — `max_peaks` keeps the first *n*. `0`, the default, keeps all.

Only peaks that are genuinely visible, answered by a ray and inside the frame
reach stage 1 at all; that part is structural and not configurable.

**Send no `peak_filter` and you get everything visible**, which is a lot: 2626
peaks at one 360° viewpoint, 542 on one 90° view. That is deliberate — the
server has no opinion about which tops are worth a label, and every property
it used to decide with is in the payload, so the decision is yours. But it is
a decision you have to make: `[">=", ["get", "dominance"], 30]` reproduces
what the old fixed threshold did, and cuts that 2626 to 946.

#### What `max_peaks` keeps

Not the highest `dominance`. Dominance is in metres and **metres are not a
rank**: a 400 m top sixty kilometres out scores far above a 90 m one two
kilometres away, while the near one fills more of the frame and is what a
viewer is looking at. The cut therefore orders by

```
rank = dominance / distance ** 0.5     where dominance >= 0
rank = dominance * distance ** 0.5     where dominance <  0
```

unless `peak_rank` says otherwise.

The two branches are not a quirk. Dominance is signed, and dividing a negative
by a larger number *raises* it, so a single expression that penalises a distant
peak starts rewarding one the moment its dominance goes negative — which in
ridge country is most visible tops. Measured on the 2631-peak Ötztal view that
prompted this: a near subordinate top sat 2471st under raw dominance, **2627th**
under naive division, and **1966th** under the rule above, which is what brings
it inside a `max_peaks: 2000` cut.

#### Filtering and ranking

Both take the same kind of expression over the same peak properties.
`peak_filter` decides what comes back; `peak_rank` decides the order and the
`rank` value returned with each peak.

**A filter earns its place where a threshold cannot go.** This says *a real
mountain however it reads from here, or anything standing out locally* — two
properties and a disjunction, which no single number expresses:

```jsonc
"peak_filter": ["case",
  [">", ["coalesce", ["get","prominence"], 0], 300], 1,
  [">", ["get","dominance"], 100]]
```

At one 360° viewpoint that takes 3032 peaks to 210, and it keeps Gerlachovský
štít — whose `dominance` of 148 m from 31 km would never have earned it.

> **A filter that yields null drops the peak.** Null is not a yes — the same
> rule `case` uses for its conditions — and `prominence`, `prom_dist_m` and
> `isolation_m` are null for some peaks. So a filter that touches one
> silently removes all of them unless you say what an absence should count as.
>
> | filter | a peak without prominence |
> |---|---|
> | `["<", ["get","prominence"], 100]` | dropped |
> | `["<", ["coalesce", ["get","prominence"], 0], 100]` | kept |
>
> Same intent, different peaks. The first asks "is its prominence under 100?"
> and gets *no answer* for every peak without one, so they all go; the second
> says "treat an absence as 0", and they all stay.
>
> Note that `coalesce` is not a formality that always changes something —
> with `[">", …, 100]` the two forms agree exactly, because `0 > 100` is false
> either way. **Which fallback you choose matters more than remembering to
> write one.**

**You may not need `peak_rank` at all.** It only matters because `max_peaks`
truncates. Peaks cost about **58 bytes each on the wire** after rounding and
gzip, so an uncapped 360° view — 3032 peaks at the densest viewpoint measured —
is around 175 KB, about two map tiles. **Send `max_peaks: 0`, rank
client-side, and the server's opinion never enters into it.**

If you do cap, the cut must use *your* criterion or it discards exactly what
you would have kept, and no re-ranking afterwards recovers it. One number
cannot express how `dominance` and `prominence` should be weighed. So the
formula can come in the request:

```jsonc
// today's default, written out — sending this changes nothing
"peak_rank": ["/", ["get", "dominance"],
                   ["^", ["max", ["get", "distance"], 1],
                         ["*", 0.5, ["sign", ["get", "dominance"]]]]]

// prominence alone
"peak_rank": ["coalesce", ["get", "prominence"], 0]

// both: standing-out from here, plus being a mountain at all
"peak_rank": ["+",
  ["/", ["get","dominance"],
        ["^", ["max", ["get","distance"], 1],
              ["*", 0.5, ["sign", ["get","dominance"]]]]],
  ["*", 0.3, ["coalesce", ["get","prominence"], 0]]]

// demote summits only depth_lift revealed
"peak_rank": ["-", ["get", "dominance"], ["*", 500, ["get", "revealed"]]]

// trust prominence less the further it had to be matched
"peak_rank": ["*", ["coalesce", ["get","prominence"], 0],
                   ["max", 0, ["-", 1, ["/", ["coalesce", ["get","prom_dist_m"], 999], 100]]]]
```

The shape is MapLibre's — JSON prefix arrays — **but this is not MapLibre
expressions and does not implement them.** The syntax is borrowed because
clients already read and write it; the operators are ours.

**Operators.** `get` `coalesce` `case` · `+` `-` `*` `/` `^` `min` `max` ·
`==` `!=` `<` `<=` `>` `>=` · `abs` `sign` `sqrt` `ln` `log2` `log10` `exp`.
`+` `*` `min` `max` and `coalesce` take any number of arguments; `-` takes one
(negate) or two (subtract). Everything is floating point, so `["/", 1, 2]` is
0.5, and comparisons yield 1 or 0 rather than a boolean.

**`case`** takes a condition, a value, optionally more pairs, and a final
fallback — an odd number of arguments, at least three:

```jsonc
// trust prominence only where it was matched closely; fall back to dominance
"peak_rank": ["case",
  ["<", ["coalesce", ["get","prom_dist_m"], 9999], 50], ["get", "prominence"],
  ["get", "dominance"]]
```

**It genuinely does not evaluate the branch it skips**, which is the reason it
exists. Selecting arithmetically cannot do that: `["+", ["*", 0, ["get",
"prominence"]], ["*", 1, 42]]` is **null**, not 42, because null times zero is
still null — so a branch reading an absent prominence poisons the answer even
where the condition said not to look. A **null or `NaN` condition is not true**
and falls through; an unknown is never a yes.

Every branch is still *compiled*, so a mistake in one this viewpoint never
reaches is a `400` now rather than a surprise at whichever viewpoint first
takes that path.

**Properties.** `dominance` `distance` `altitude` `ele` `x` `y` `revealed`
`prominence` `prom_dist_m` `summit_moved` `isolation_m`. Spelled exactly as
the payload spells them. `revealed` and `summit_moved` are 0 or 1, so weight
them arithmetically.

**Nulls are real.** `prominence`, `prom_dist_m` and `isolation_m` are null
wherever no summit was found near the peak's node (see `summit`), and
`prominence` and `isolation_m` also where the measurement could not finish
(see [Prominence](#prominence)); null
propagates through every operator — `["*", 0, ["get",
"prominence"]]` is null, not 0. Only `coalesce` stops it. A formula that
forgets ranks those peaks **last**, which is loud; treating a missing
prominence as 0 would rank real mountains as flat, which is not.

**Anything unusable ranks last.** Null, `NaN` and infinity — from `ln(0)`,
`0/0`, a negative base to a fractional power — all sort worst. A peak the
formula could not score is never promoted by that failure.

**Mistakes are `400`s, not surprises.** Unknown operator, unknown property,
wrong arity and unbalanced expressions are all rejected before a render slot
is taken, naming the JSON path:

```
peak_rank: unknown property `prominance`; expected one of dominance, distance,
altitude, ele, x, y, revealed, prominence, prom_dist_m at $[1]
```

A misspelled property is the mistake most worth catching this way — MapLibre
itself would return null for it and rank every peak identically, with nothing
to say why.

Filtering and ranking stay separate stages, and that is deliberate: what comes
back is one question, what order it comes back in is another, and collapsing
them means a peak can be dropped for being badly *placed* rather than for being
uninteresting. The two can disagree, and nothing stops them: a filter on raw
`dominance` metres can drop a near top that `peak_rank` would have put above
distant ones that pass. If that matters, filter on the same expression you
rank by.

`dominance` itself is untouched in the payload, so a client is free to re-rank
however it likes — the ordering only decides *which* peaks survive to be sent,
and with `max_peaks: 0` it decides nothing at all.

```json
{
  "osm_id": 477984782,
  "name": "Babia Góra / Babia hora",
  "type": "peak",
  "ele_osm": "1725",
  "lon": 19.5296, "lat": 49.5731,
  "ele": 1722.6,
  "distance": 63133.4,
  "azimuth": 316.3,
  "altitude": -1.09,
  "x": 326.4, "y": 181.8,
  "visible": true,
  "revealed": false,
  "dominance": 412.8,
  "prominence": 1518.0,
  "prom_dist_m": 22.4,
  "rank": 1.643
}
```

| field | meaning |
|---|---|
| `osm_id` | OSM node id — resolve names, `name:*`, wikidata etc. from OSM |
| `name`, `ele_osm` | as imported; `ele_osm` is the raw tag, unparsed |
| `ele` | elevation of the summit: the highest point of the full-resolution DTM near the OSM node — **prefer this**, OSM's `ele` is unreliable. Where the peaks file has none, the pyramid at the node, which reads lower: the level averages the summit |
| `isolation_m` | ground metres to the nearest ground higher than the summit |
| `prom_res_m` | ground size of the cells the key col was found on: a few metres where national data reaches it, tens where only GEDTM30 does; see [Prominence](#prominence) |
| `summit` | what the DTM shows at the OSM node: `found` (a summit near it — `lon`/`lat` are the summit's where national data found it, the node's where only GEDTM30 did), `weak` (a top rising under 5 m — the node's position, values kept), `edge` (the highest ground near it is on a slope, rising past the search — the node's position, no values), `shared` (a nearer node owns the same summit — no values), `none` (no data) |
| `distance` | metres, great-circle |
| `azimuth` | degrees clockwise from north |
| `altitude` | degrees above horizontal from the eye, including curvature and refraction — the true angle, unaffected by `depth_lift` |
| `x`, `y` | position in the image, **output pixels**, origin top-left — `y` *does* follow `depth_lift`, so place labels by this, not by `altitude` |
| `revealed` | `true` where `depth_lift` is what brought the summit into view: it is drawn and labelled, but the eye could not see it from here. Always `false` without a lift |
| `dominance` | **metres** the summit stands above the terrain around it, **signed**, measured from this viewpoint |
| `prominence` | **metres** of topographic prominence, precomputed and viewpoint-independent, or **`null`** where it is unknown — never "prominence 0"; see [Prominence](#prominence) |
| `prom_dist_m` | **metres** between the OSM node and the DTM summit the values were measured at, or `null` where no summit was found near the node |
| `summit_moved` | `true` where the summit was deliberately taken away from the node, on a twin top or by an override, so a large `prom_dist_m` is no reason for doubt; see [Prominence](#prominence) |
| `rank` | the value this peak was ordered by — whatever `peak_rank` computed, or the built-in criterion where none was given. Returned so an ordering can be **inspected rather than inferred**: send a formula and read back what it produced for each peak. A client that re-ranks can reuse it instead of recomputing. Peaks are sorted by it, descending |

This is what makes a summit worth a label: one standing clear of its
neighbours reads as a peak, one on a long level ridge does not, however tall
it is. Measured within 3 km of the summit, walking out each way until the
ground rises above it and taking the higher of the two lowest points — the
shape of topographic prominence, and close to it where positive: Slavkovský
štít measures 338 m against a true 370 m, Východná Vysoká 207 m against ~180 m.

**Not called prominence, because it is signed and prominence is not.**
Topographic prominence is non-negative by definition, so a field promising it
would invite comparison against published figures for tops that score below
zero. A top that never rises clear of its own ridge scores how far the ridge
stands over it: −37 m for a shoulder, −281 m for a bump inside a massif. In
ridge country most visible tops are like this — from one viewpoint above
Krompachy, 167 of 219. They are still real, still worth labelling when there
is room, and the sign is what lets you order them.

The two halves are one continuous scale in metres, not two quantities glued
together: flatten a top until its col rises to the summit and it passes
through zero; drop it a metre below the ground beside it and it reads −1. So
rank on the value, but do not treat it as a magnitude — `Math.abs` or a
`size ∝ dominance` rule will put the least significant tops on top.
`dominance: 0` means only that nothing at the peak's own depth was found to
compare it against.

One honest limit: where a valley runs alongside a peak rather than a ridge,
the figure reads the valley depth and comes out high. Terrain hidden behind
nearer ground no longer biases it — the measurement uses every elevation the
ray marcher sampled, not only the surfaces that ended up drawn.

**Visibility barely depends on render quality, but "barely" is not "not at
all".** It is asked of the ray marcher directly, against the horizon it already
tracks, rather than read back out of the finished image, which is what removed
the large swings. One viewpoint measured across `step` 0.2→0.05 and
`supersample_x` 1→9 returned 765–778 peaks agreeing on all but ~1%; another,
across `step` 0.2 / `ssx` 1 against `step` 0.05 / `ssx` 3, returned 366 and 363
visible peaks sharing only 349 — **8% disagreement**. Coarse rays simply miss
gaps that fine rays find. Do not treat the set as reproducible across tiers.

**`dominance` no longer moves with quality.** It used to: it was measured from
whatever rays the image needed, so `step: 0.2, ssx: 1` sampled a summit's
neighbourhood along 1800 bearings where `step: 0.05, ssx: 3` used 21 600, and
more bearings find more of the ground beside it. A client rendering a preview
and the real tier behind it got two different label sets for one viewpoint —
**14 of 40 labels changed** at one viewpoint — and watched names swap as the
second image landed.

It is now measured on its own angular grid, `peak_profile_step` degrees wide,
with exactly one ray per column however many crossed it. Same viewpoint, same
two tiers, capped at 40: **40 of 40 identical.** Across all visible peaks the
score now differs between those tiers by a median of **1.1 m** (was 10.1), 4.0 m
at the 90th percentile (was 50.6), and 7.5 m at worst (was 326).

Not exactly zero, because the ray nearest a column's centre is not at the same
bearing in both tiers — it is within half a ray spacing, which is metres of
ground. What is gone is the systematic part.

> **This changed the numbers.** A full-quality render now measures dominance on
> a 0.2° grid rather than its own 0.017° rays, and scores shift accordingly:
> median −4.8 m at one viewpoint, but reshaped rather than merely moved, so
> more peaks clear a given threshold than before. If your label density was
> tuned against the old numbers, re-check it.

**Visibility is a separate matter and still moves.** It is decided from the two
rays bracketing each summit, which are 0.2° apart at preview quality and 0.017°
apart at full — so marginal peaks still appear and disappear. Measured above:
366 against 363 visible, sharing 349. It did not show in the capped set because
the disputed peaks rank low, but a client asking for hundreds of labels will
still see churn in the tail.

#### Progressive rendering

Both passes measure `dominance` on the same fixed grid, so they agree about it
whatever quality you ask for. `meta.peak_profile_step` reports that grid, so a
client can assert rather than assume.

Asking for peaks on **one** pass only is still the strongest guarantee, and it
takes the peak work off the expensive render:

```jsonc
// preview — labels land immediately and never move again
{ "step": 0.2,  "supersample_x": 1, "peaks": true  }
// final — image only
{ "step": 0.05, "supersample_x": 3, "peaks": false }
```

Then rescale the positions, because `x` and `y` are in **output pixels** and
the two images are not the same size. Both are the same view, so it is one
factor:

```js
const k = stepOfPeaksPass / stepOfImagePass;   // 0.2 / 0.05 = 4
const px = peak.x * k, py = peak.y * k;
```

Which pass to take them from is a real trade-off. The preview gives labels at
once and drops the peak work from the expensive render; the final gives the
better-measured set, since coarse rays miss ground beside a summit and bias its
`dominance` upward. What you cannot have, until dominance stops being measured
from the render, is both — and asking twice guarantees the disagreement is
visible.

**That is what `prominence` is for**, and it now ships: computed once from the
DEM across the continent and stored with the peak, so it is identical from
every viewpoint and costs nothing per request. It does not replace `dominance`
— the two answer different questions, and a summit seen end-on along its own
ridge genuinely is unremarkable from there. See [Prominence](#prominence).

Metres, not degrees, because degrees are not comparable across distance: a 2 km
hill subtends more than the whole High Tatra range and would outrank every
summit in it. The reverse also holds — ranking purely by metres puts a big
distant massif above a nearby hill that fills far more of the frame — which is
why the `max_peaks` cut weighs distance in, and why you should too when placing
labels. `dominance` is reported raw so you can.

`x` and `y` are fractional — place labels at sub-pixel positions.

Only `osm_id` is needed to identify a peak; everything else about it (names in
every language, wikipedia, etc.) should come from OSM, since this service's
copy carries only what its import kept.

### Prominence

`dominance` says whether a summit stands out **from where you are standing**.
`prominence` says whether it is a mountain at all. They are different questions
and neither answers the other: measured across two Slovak viewpoints, of 75
summits visible from both, **20% flipped the sign of their dominance** and 40%
of those earning a label from one viewpoint were dropped by the other.
Prominence does not move, which is why it can name Gerlachovský štít from
100 km away when dominance — measured within 3 km — can only report that it
does not stand out from its neighbours at that range.

It is precomputed by `dem-tool prominence`, from the same pyramid the
panoramas are rendered from; nothing is computed per request.

#### How it is measured

Each OSM peak is moved to the highest ground within 100 m of its node on the
national DTM, or within 250 m where only GEDTM30 covers it — or where the
national data ends within 100 m of it, at a border or a coast.

A mountain can have two near-equal tops and be named on the lower one. So on
national data a **named** peak is measured at the highest top within 500 m of
that summit where it is at most 10 m higher, lies across a col less than 30 m
deep, is a top and not a slope rising on past the search, stands out more than the
peak's own summit does, and has no other named peak nearer to it. All its values, its
position and its route are then that top's, `prom_dist_m` says how far it lies
from the node, and an unnamed peak on it is `shared`. A reviewed override can
place a summit too; [`GET /peak`](#get-peakosm_id)'s `summit_moved` tells
which.

From the summit a flood
spreads, always into the highest cell beside it, until it first reaches ground
higher than the summit; the lowest height it passed on the way is the **key
col**, and prominence is the summit's full-resolution elevation less the col.
That is the definition, not an approximation of it: by the time a flood
reaches higher ground it has seen every cell above the col, so no other route
can have a higher one. An island's col is the sea.

A flood starts on the finest level and moves to coarser ones as it grows: a
major summit's col may be hundreds of kilometres away, past what a flood on
6 m cells can cover. A col found on coarse cells is then looked for again on
the finer levels the floods use — about 100 m, 25 m and 6 m cells — in turn, flooding only along the route the coarser flood
took and a couple of its cells either side — averaging blurs a narrow pass,
and on 400 m cells the lowest point of a route can lie tens of kilometres from
the real one. The search stops refining where that corridor runs out of data
on a level. **`prom_res_m` is the size of the cells the col was last found
on**: a few metres on national data, tens on GEDTM30.

Cut terrain counts: the DTMs are bare earth, so a railway or motorway cutting
through a pass lowers it. Gerlachovský štít's col, in the Moravian Gate north
of Bělotín, comes out at 295.7 m where maps give about 300 m.

`isolation_m` is found much the same way: rings outwards from the summit to
the nearest ground higher than it, in ground metres, each level carrying on
from where the finer one stopped.

#### Which data a value comes from

Each peak names the datasets its values were computed from, as
[`meta.sources`](#meta) names them:

- `ele_source` — the dataset the summit's elevation was read from
- `prominence_sources` — the summit's dataset, and the datasets under every
  cell the floods looked at: a different height anywhere among them could have
  moved the col. For a major summit that is half a continent
- `isolation_sources` — the datasets within `isolation_m` of the summit

They are told apart on the same ~1 km coverage cells crediting uses, so a
dataset just across a border from the ground read can be named too.

#### When a value is missing

`summit` says what the DTM shows at the node, and with it why a value may be
absent:

| `summit` | meaning | `lon`/`lat` | values |
|---|---|---|---|
| `found` | a summit near the node | the summit's, where national data found it | all |
| `weak` | a top rising less than 5 m from its surroundings | the node's | kept |
| `edge` | the highest ground near the node lies on the edge of the search: the node is on a slope or a shoulder, not a summit | the node's | none |
| `shared` | a nearer node owns the same summit — of several nodes named on one top, one carries it | the node's | none |
| `none` | no data around the node | the node's | none |

A `found` summit can still lack a prominence: when its flood reaches the edge
of the data before finding higher ground, the col lies outside what this
service knows, and **no value is better than a guess**. The same holds where
a flood would outgrow the largest one allowed: 50 million cells of about
300–600 m.

`isolation_m` is missing likewise where unknown ground lies nearer than any
higher ground found, and where no higher ground lies within several hundred
kilometres — about 900 km at 45°N, 570 km in southern Norway: the search goes
no farther.

## Depth

A distance for every pixel, so the client can answer "how far is that ridge?"
under the cursor.

Encoding, in order: distance → logarithmic 16-bit → quantised by `depth_step`
→ delta-coded along each row → gzip. `0` means sky, and **only** sky:
quantisation never floors real ground onto that sentinel. Ground closer than
`near_m` saturates at `near_m` rather than reading as sky, so from a normal eye
height the bottom of the frame is terrain at 10 m, not a hole.

A pixel holds the nearest ground inside it, except the topmost ground pixel of
each column, which holds the farthest: that is the skyline, and over a sea or
a plain one pixel there can span tens of kilometres up to the horizon.

Logarithmic because the useful precision is relative — a metre matters at 200 m
and is meaningless at 200 km. One unit is 0.0162% of the distance, so
`depth_step: 4` is ±6 m at 20 km.

| `depth_step` | 360° size | error at 20 km |
|---|---|---|
| 1 | 1.16 MB | ±2 m |
| 4 | 0.79 MB | ±6 m |
| 16 | 0.48 MB | ±26 m |

### Decoding

> **Accumulate modulo 65536.** Values span 0–65535 while the deltas are signed
> 16-bit, so a delta between sky and distant terrain overflows deliberately.
> Masking makes it come out right; omitting the mask gives silently wrong
> distances, not an error.

```js
const res = await fetch('/panorama', {
  method: 'POST',
  headers: { 'content-type': 'application/json' },
  body: JSON.stringify({ lon: 20.134, lat: 49.164, az: 300, fov: 60, depth: true }),
});

const fd    = await res.formData();
const meta  = JSON.parse(fd.get('meta'));
const image = URL.createObjectURL(fd.get('image'));

const deltas = new Int16Array(await new Response(
  fd.get('depth').stream().pipeThrough(new DecompressionStream('gzip'))
).arrayBuffer());

const { width, height } = meta;
const { near_m, far_m } = meta.depth;
const logNear = Math.log(near_m);
const logSpan = Math.log(far_m) - logNear;

const depth = new Uint16Array(width * height);
for (let row = 0; row < height; row++) {
  let acc = 0;
  for (let col = 0; col < width; col++) {
    const i = row * width + col;
    acc = (acc + deltas[i]) & 0xffff;      // <- the mask matters
    depth[i] = acc;
  }
}

/** Distance in metres at a pixel, or null for sky. */
function distanceAt(x, y) {
  const v = depth[y * width + x];
  return v === 0 ? null : Math.exp(logNear + ((v - 1) / 65534) * logSpan);
}
```

`DecompressionStream` is native in current browsers; no library is needed.

## `POST /viewshed`

What can be seen from a point, as a map overlay: a square RGBA image in Web
Mercator, centred on the viewpoint, transparent where nothing is visible.

```jsonc
{ "lon": 20.888781, "lat": 48.878479, "radius": 30000, "scale": 20 }
```

| field | type | default | meaning |
|---|---|---|---|
| `lon`, `lat` | number | — | viewpoint |
| `radius` | number | `30000` | how far to look, ground metres; positive, at most 300 000 |
| `scale` | number | `20` | ground metres per pixel, positive |
| `eye` | number | `1.7` | eye height above ground |
| `eye_search_radius` | number | `10` | as for panoramas (0–200) |
| `target_height` | number | `0` | height of the thing looked *at*, metres (0–1000) |
| `color` | string | `#ffd666` | overlay colour, `#rrggbb` |
| `gamma` | number | `1` | curve on the opacity, `alpha ** (1/gamma)` (0.1–10); above 1 lifts grazing ground |
| `alpha_floor` | number | `0` | least opacity visible ground may take (0–1); a stencil rather than a shading |
| `format` | string | `avif` | `avif` or `png` |
| `quality` | int | `95` | AVIF quality, 1–100; PNG ignores it but still rejects values outside the range |

`radius` and `scale` together fix the image size — `2 × radius / scale` on a
side — and are **validated together**, because neither looks unreasonable
alone: a 100 km radius is fine, 5 m per pixel is fine, and asking for both is a
40000 × 40000 raster. The pair must come to no more than **96 M pixels**, which
for a square image means **9797 px a side**.

That is a total, not a side length, so it trades against `radius`:

| `radius` | finest `scale` | image |
|---|---|---|
| 10 km | 2.05 m | 9756² |
| 30 km (default) | **6.13 m** | 9788² |
| 50 km | 10.21 m | 9794² |
| 100 km | 20.42 m | 9794² |
| 300 km (max) | 61.3 m | 9788² |

**Set `scale` from the data, not from the cap.** The finest pyramid level is
6.27 m of ground in the LiDAR countries and 30 m everywhere else, and the
marcher steps by cell size — so anything finer is more pixels carrying no more
information, at quadratic cost. Around 6–10 m is the useful floor over LiDAR,
30 m for anything wide or outside the surveyed countries.

Measured at these settings, warm:

| request | wall | payload |
|---|---|---|
| 30 km @ 12.25 m | 9 s | 2.9 MB |
| 30 km @ 6.1 m | 16 s | **9.1 MB** |
| 100 km @ 20.5 m | 36 s | 6.4 MB |
| 300 km @ 61.3 m | 19 s | 1.9 MB |

**The payload is the real cost of a fine scale, not the compute.** A 30 km
viewshed at 6.1 m is 9 MB — three times the 300 km one, because near terrain
at full resolution is all edges and edges do not compress. Peak memory is about
0.6 GB for a full-size raster, and renders are serialised, so that is one
request's worth rather than everyone's.

The response is the same multipart shape as a panorama: `meta` plus `image`.
`meta.bounds` is `[west, south, east, north]` in degrees, which is what a
Leaflet `ImageOverlay` wants:

```js
const { bounds } = meta;
L.imageOverlay(URL.createObjectURL(image), [
  [bounds[1], bounds[0]],
  [bounds[3], bounds[2]],
]).addTo(map);
```

`meta.sources` names the terrain models behind the disc, exactly as for a
panorama.

### What the opacity means

Not a flat stencil. Opacity is the **projected area** of each patch of ground —
the sine of the angle between the line of sight and the surface — so a slope
facing you is solid and one seen edge-on fades out. That is what you actually
see of it: a hillside at five degrees of grazing shows under a tenth of its
area.

One consequence worth expecting: ground close to the viewpoint on a convex
summit reads faint, because you are looking along it rather than at it, even
though it is unmistakably visible.

#### Making it read stronger

The faintness is in the pixels, not in the compositing, so client-side opacity
cannot recover it: most of a large viewshed is distant, gently sloping ground
seen near edge-on, and lands at 0.05–0.15. **`gamma` reshapes it**, applying
`alpha ** (1/gamma)`:

| `gamma` | a 0.09 slope reads | a 0.5 slope reads |
|---|---|---|
| 1 (default, measured) | 0.09 | 0.50 |
| 2 | **0.30** | 0.71 |
| 3 | 0.45 | 0.79 |

A curve rather than a gain, deliberately. Any multiplier large enough to
rescue the far field drives the near field to solid and throws away the
projected-area gradation, which is the part worth keeping — a gamma lifts the
faint end while leaving the ordering intact and both endpoints fixed, so
nothing saturates and nothing vanishes however hard it is pushed. Measured on
a 25 km viewshed, mean alpha roughly doubles at `gamma: 2` and rises 2.5× at
`gamma: 3`, with the shading structure still legible at both.

`alpha_floor` is the blunter instrument: visible ground never falls below it,
whatever the geometry says. `alpha_floor: 1` is a plain stencil — visible or
not, nothing in between. **Neither knob can make hidden ground appear.** The
render writes only where something is visible, so transparency still means
exactly "not visible from here".

`gamma: 2` is a good starting point for an overlay meant to be read at a
glance; leave it at 1 when the opacity is being interpreted quantitatively.

### Cost

Rays are derived from the rim — two per pixel of circumference — and each is
drawn as a line rather than plotted where it lands, since the marcher steps by
DEM cell and that can exceed a pixel. One ray per pixel and dots instead of
lines left the far field stippled: 31% of the outer annulus covered against 96%
near the middle.

A 30 km radius at 20 m is 3000 × 3000 px and 18 850 rays; a 40 km radius at
25 m is 3200 × 3200 and 20 107 rays, about 3 s warm. Cold, expect several times
that while the DEM blocks come off disk. It shares the render queue with
panoramas, one at a time.

### Put the viewpoint on the summit, not near it

A viewshed is far more sensitive to the exact viewpoint than a panorama is, and
the difference is not subtle. From Gerlachovský štít's nominal coordinates the
DEM reads 2575 m, while the true summit is 2653 m about 75 metres away — so the
eye sits below the ridge beside it, which blocks that whole side:

| viewpoint | eye | coverage |
|---|---|---|
| nominal coordinates | 2587 m | **10%**, nothing at all to the north or east |
| DEM maximum, 75 m away | 2654 m | **37%**, all quadrants |

`eye_search_radius` helps but only samples a ring of eight points at that exact
radius, not the disc inside it, so widening it can miss a summit it steps over.
If the viewpoint comes from a peak database rather than from the user's finger
on the map, snap it to the local DEM maximum first.

### Two limits worth telling users

**It is bare earth.** No trees, no buildings. In forest or town it will say you
can see more than you can, sometimes much more.

**It is only as good as the DEM** — 1 m LiDAR in the surveyed countries, 30 m
GEDTM30 elsewhere. The [coverage](#where-it-runs) applies here as it does to
panoramas.

## `GET /sun`

Each day's sunrise and sunset over the terrain: when the sun's upper limb
first clears the skyline and last drops behind it. Free and outside the render
queue.

`GET /sun?lon=19.94&lat=49.18&days=1782079200000,1782165600000,...`

| Parameter | Default | |
|---|---|---|
| `lon`, `lat` | — | Viewpoint, degrees. |
| `days` | — | The days' edges, epoch ms, comma-separated: n + 1 for n days, 1–31 days, each 1–26 h long, within 1900–2200. The caller's local midnights, so time zones stay with the caller. |
| `eye`, `eye_search_radius`, `range` | 1.7, 10, 300000 | As for [`/panorama`](#request). |

```json
{
  "elevation": 1012.3,
  "days": [{ "rise": 1782105912000, "set": null, "hidden": false }],
  "sources": [{ "source": "sk", "attributions": [] }]
}
```

- `elevation`: the eye, metres — ground (local maximum within
  `eye_search_radius`) plus `eye`.
- `rise`, `set`: epoch ms, to the second. `null` where the skyline can't say:
  no coverage at that bearing, a polar day or night, or a horizon above 35°.
- `hidden`: the sun stays behind the terrain all day — the skyline read and
  above it throughout −3°..35°, and the sun never higher. A gap in coverage on
  its path leaves this `false`. Both times are then `null`.
- `sources`: the models along the bearings looked at, credited as in a
  panorama's `meta`.

A viewpoint with no elevation data is a 404.

**How it is found.** The sun is followed minute by minute through limb
altitudes −3° to 35°. Rays every 1° across all the bearings it takes there
find each crossing roughly; rays every 0.05° within 1.5° of those bearings
then place it, shared by days that cross near each other, and each crossing is
bisected to under a second. A crossing found where the fine rays end draws more
of them past that edge, up to three times. A request casts at most 2000 fine
rays, earliest days first; later days read the coarse rays wherever no fine ones
were cast, and only the far days of a long request reach that. At most
two requests compute at once, on a pool of two threads, so `/sun` takes no
more than two cores from a render. The horizon is the angle a panorama's skyline shows
without a `depth_lift`; the sun's position is apparent and topocentric, with
astronomical refraction. A notch or spike narrower than the 1° coarse rays,
away from any rough crossing, can be missed.

## `POST /sun/route`

Where the sun stands at each point of a route when it is passed, and how high
the skyline reaches under it. Free and outside the render queue.

```json
{ "points": [[20.13, 49.16, 1782105912000], [20.14, 49.16, 1782106500000]] }
```

| Field | Default | |
|---|---|---|
| `points` | — | 1–2000 of `[lon, lat, epoch ms]`, within 1900–2200. |
| `eye`, `eye_search_radius`, `range` | 1.7, 10, 300000 | As for [`/panorama`](#request). |

```json
{
  "azimuth": [51.2, 57.9],
  "altitude": [0.41, 5.37],
  "horizon": [4.1, null],
  "sources": [{ "source": "sk", "attributions": [] }]
}
```

One value per point, in order, degrees to two decimals:

- `azimuth`, `altitude`: the centre of the sun's disc, apparent, as `/sun` has
  it. The disc's radius is 0.27°, so its upper limb clears the skyline where
  `altitude + 0.27 > horizon`.
- `horizon`: the skyline's altitude at that azimuth. `null` where there is no
  elevation data, and where the upper limb is under −3°, which no skyline shows.
- `sources`: the models the rays crossed, gathered from up to 64 of the points.

One ray is cast per point. One request computes at a time, on a pool of two
threads apart from `/sun`'s. Hanging up stops the work. 50 s of waiting for
a turn, or 20 s of computing, is answered with a 503: points strewn far apart
share no terrain.

## `GET /peak/{osm_id}`

One peak from the peaks file by its OSM node id, as a GeoJSON feature with
every value measured for it — the panorama's peaks carry only those a label
needs. Its route is [asked for apart](#get-peakosm_idroute).

```json
{
  "type": "Feature",
  "geometry": { "type": "Point", "coordinates": [20.134026, 49.164029] },
  "properties": {
    "osm_id": 26862937, "name": "Gerlachovský štít", "type": "peak",
    "ele_osm": "2655", "ele": 2654.7, "summit": "found",
    "prominence": 2359.0, "prom_dist_m": 2.4, "prom_res_m": 6.0,
    "isolation_m": 515591.0,
    "osm_lon": 20.1340595, "osm_lat": 49.1640319,
    "col_ele": 295.7, "col_lon": 17.765021, "col_lat": 49.584869,
    "ele_source": "sk",
    "prominence_sources": "sk,pl,ch,at,de_bw,de_by,de_sn,de_th,cz,gedtm30",
    "isolation_sources": "sk,pl,hr,si,at,it,de_bb,de_by,de_sn,cz,gedtm30",
    "col_osm_id": null, "col_name": null
  }
}
```

The point is where `lon`/`lat` put the peak in a panorama: the summit found on
national data, else the OSM node. Fields as for a panorama's
[peaks](#peaks), and:

| field | meaning |
|---|---|
| `type` | the OSM `natural` tag: `peak` or `volcano` |
| `osm_lon`, `osm_lat` | the OSM node's position |
| `col_ele`, `col_lon`, `col_lat` | the key col: its height and the centre of the cell it was found on, `prom_res_m` across. Null without a prominence, and for an island, whose col is the sea |
| `ele_source`, `prominence_sources`, `isolation_sources` | the datasets each value was computed from, comma-separated; see [Prominence](#prominence) |
| `col_osm_id`, `col_name` | the OSM `natural=saddle` or `mountain_pass=yes` node nearest the key col, within 200 m or twice `prom_res_m`, whichever is more — by where the DTM puts the saddle (see [`GET /saddle`](#get-saddleosm_id)). Null where none is |
| `better_top_ele`, `better_top_lon`, `better_top_lat` | a top within 500 m of the summit, at least 2 m higher, that the node's `ele` — 3 m or more above the summit — fits better: the node probably sits on a lower knoll beside what it names. Null otherwise |
| `summit_moved` | why the summit is not the one beside the node: `twin_top` or `override`; see [Prominence](#prominence). Null where it is |

`404` for an id the peaks file does not hold, or when the service runs without
one; `400` for an id that is not a number.

## `GET /peak/{osm_id}/route`

The peak's route: the way from the summit over the key col to the first
ground higher than the summit, as a GeoJSON LineString feature. It is the line
the flood took, which keeps to the highest ground it can, so mostly to
ridges, and is stored to within a cell of `prom_res_m`.

```json
{
  "type": "Feature",
  "geometry": { "type": "LineString", "coordinates": [[20.134034, 49.163999], "…"] },
  "properties": { "osm_id": 26862937 }
}
```

A major summit's runs to another range, so it is asked for apart from the
peak, and only when it is drawn: Gerlachovský štít's crosses the Moravian Gate
to the Alps, 61,090 points. `?simplify=<metres>` returns it within that many
ground metres instead:

| `simplify` | points | bytes | gzipped |
|---|---|---|---|
| — | 61,090 | 1.3 MB | 366 KB |
| `10` | 37,057 | 798 KB | 238 KB |
| `50` | 7,722 | 166 KB | 58 KB |
| `200` | 2,306 | 50 KB | 19 KB |
| `1000` | 475 | 10 KB | 4 KB |

A minor top's is a few hundred bytes whatever is asked. `404` where the peak
has no route — no prominence, or an island's, whose col is the sea; `400` for
an id that is not a number or a `simplify` outside 0–100000.

## `GET /saddle/{osm_id}`

One OSM saddle — a `natural=saddle` or `mountain_pass=yes` node — moved onto
the saddle point the DTM shows near it, as a GeoJSON feature.

```json
{
  "type": "Feature",
  "geometry": { "type": "Point", "coordinates": [20.089668, 49.176133] },
  "properties": {
    "osm_id": 11453832095, "name": "sedlo Váha", "ele_osm": "2337",
    "ele": 2336.4, "depth_m": 66.1, "res_m": 6.0, "saddle": "found",
    "dist_m": 19.4, "osm_lon": 20.0898676, "osm_lat": 49.1760172,
    "ele_source": "sk",
    "key_col_of_osm_id": 1862536196, "key_col_of_name": "Rysy"
  }
}
```

A saddle is where two higher areas join as the level drops. Within 150 m of
the node on national data, 300 m where only GEDTM30 covers it, every such
point is a candidate, and its **depth** is how far it lies below the lower of
the two areas it joins. The node's saddle is the nearest candidate at least
2 m deep — on a ridge of notches the deepest within reach is often a
neighbour's — and is then found again on the full-resolution raster around
it.

| field | meaning |
|---|---|
| `ele` | the saddle point's elevation on the full-resolution raster |
| `depth_m` | metres below the lower of the two areas it joins, within the search: where the ground rises on past it, the real depth is more |
| `res_m` | ground size of the cells it was found on |
| `saddle` | `found`; `weak`, under 2 m deep; `edge`, no saddle within the search, or one on its rim — the node is on a slope; `shared`, a nearer node owns the same saddle point; `none`, no data |
| `dist_m` | metres from the OSM node to the saddle point |
| `osm_lon`, `osm_lat` | the OSM node's position; `lon`/`lat` are the saddle point's where a `found` saddle is on national data, else the node's |
| `ele_source` | the dataset `ele` was read from |
| `key_col_of_osm_id`, `key_col_of_name` | the most prominent peak whose key col this saddle is — the peak's `col_osm_id` names it back |

`404` for an id the peaks file does not hold, `400` for one that is not a
number.

## `GET /progress/{token}` — live progress

A render takes tens of seconds and the response arrives all at once at the end,
so progress comes over a side channel. Invent a token, send it with the
request, and subscribe to it separately. Nothing about the request or the
response changes; progress is opt-in.

```js
const token = crypto.randomUUID();

const events = new EventSource(`${BASE}/progress/${token}`);
events.onmessage = (e) => {
  const { phase, ahead, percent, final } = JSON.parse(e.data);
  // queued  -> "waiting, N ahead"
  // rendering / encoding -> percent
  if (final) events.close();
};

const res = await fetch(`${BASE}/panorama`, {
  method: "POST",
  headers: { "Content-Type": "application/json", "X-Job": token },
  body: JSON.stringify({ lon, lat }),
});
```

| field | meaning |
|---|---|
| `phase` | `queued`, `rendering`, `encoding`, `done`, or `unknown` |
| `ahead` | renders that must finish before yours starts; 0 means next |
| `percent` | 0–100 through the current render |
| `final` | last event on this stream — close on it |

Both `/panorama` and `/viewshed` accept `X-Job`.

**Subscribe first, then post.** The stream tolerates either order — an unknown
token reports `phase: "unknown"` and keeps waiting for about ten seconds rather
than 404ing — but subscribing first means you never miss the queued phase.

**`percent` is a percentage, not a clock.** It counts output columns for a
panorama and rays for a viewshed, and those are not equal work: a column of sky
costs less than one of near terrain, so the rate drifts a few percent. Deriving
an ETA is left to the client, which knows when it started and can smooth as it
likes.

**Close on `final`, not on a phase.** A stream can end for reasons that are not
"the render finished": the request may have been rejected before it ever
registered — a 400, or a full queue — or nothing may ever arrive under that
token, in which case the stream gives up after about ten seconds with
`phase: "unknown"`. Every one of those endings carries `final: true`. A browser
reconnects an `EventSource` automatically, so a client watching only for
`done` would reopen for ever in those cases.

**One token, one request.** A token already in use is refused progress rather
than taking over the entry, so reusing one across a retry or across a panorama
and a viewshed gives the second request no progress rather than corrupting the
first's. Use a fresh token each time.

It needs a second connection alongside the one the render is using. That is
fine in a browser — six per origin — but progress will not work behind anything
that serialises requests per client.

## Coordinates

- **Azimuth** — degrees clockwise from north. `az` is the *left edge* of the
  frame, not its centre.
- **Altitude** — degrees above horizontal from the eye, so the horizon is near
  0 and slightly negative from a summit.
- **Image** — origin top-left. `x = ((azimuth - az_start) mod 360) / step`,
  `y = (alt_max - altitude) / step`.

> **`y` needs a term for `depth_lift`.** With a lift the row is
> `y = (alt_max - (altitude + depth_lift * distance / range)) / step`, because
> terrain is raised in proportion to its distance. The formula above is the
> `depth_lift: 0` case. Using it under a lift puts a label 60 px off for a
> summit at `range` with `depth_lift: 3` and `step: 0.05` — and inverting a
> hovered row back to an altitude needs the distance from the depth buffer
> before the term can be removed. Peaks already come back with `y` computed
> correctly; this matters for overlays a client positions itself.

For a 360° render the image wraps: column `width - 1` is adjacent to column 0,
so it can be panned continuously or tiled as a cylinder.

## Errors

| status | when |
|---|---|
| `400` | `alt_max` not greater than `alt_min`; a frame that rounds to zero columns or rows; pixel or ray limit exceeded |
| `500` | render failed — most often the viewpoint has no elevation data |
| `503` | shutting down |

**Nothing is clamped.** Any number outside the range given for it in the
tables above is a `400` naming the field, on both endpoints — a request served
at values it did not ask for is a render the caller cannot reason about, and it
hides whatever sent the wrong number. `ridge_strength` is the one field with no
upper bound, so only a negative one is refused.

A non-finite value in any numeric field is refused the same way, though the
JSON parser rejects `NaN` and `Infinity` before the check ever sees them, so
that one is belt and braces rather than something you can trigger.

## Caveats worth surfacing to users

**The DTM is bare earth.** Forests are invisible: a panorama sees through
20–40 m of canopy. libremap.sk behaves the same way and PeakFinder-class tools
accept it, but it is by far the largest source of error here — around 200×
bigger than the difference between national datasets at a border.

**Coverage varies.** Where national LiDAR exists the near field is derived from
1 m data at 6.27 m resolution; elsewhere the fallback is 30 m GEDTM30. The
transition is seamless but detail is not uniform.

### Viewpoint elevation

**It is the local maximum** within `eye_search_radius`, not the value at the
exact point. The pyramid stores a 6.27 m average, and averaging costs a summit
more the sharper it is, so the raw value reliably sits below where a person
would stand — putting nearby rock above the eye. Set the radius to 0 to
disable, and expect summit views to suffer.

**Sub-pixel viewpoint accuracy matters on peaks.** A few metres off a summit
can place terrain above the eye. When a user taps a named peak, resolve to the
local maximum rather than passing the tapped coordinate through.

**`depth_lift` breaks the "you can see this" promise.** With a lift the render
is a drawing, not a photograph: labelled peaks marked `revealed` are hidden
from the actual viewpoint, and the depth buffer describes where terrain was
*drawn*, so a pixel's distance no longer implies a clear line of sight to it.
Anything doing "what can I see from here" should ask
[`/viewshed`](#post-viewshed) or render without a lift.

**A 360° image is 7200 px wide** at the default step, which can exceed texture
and canvas limits on older mobile GPUs. Either request `step: 0.1` (3600 px) or
split the image client-side.

## Not implemented yet

- **OpenAPI** — this file is the only reference; nothing machine-readable is
  served. `utoipa` (derived schemas, `#[utoipa::path]` per handler, the spec at
  `/openapi.json`) fits axum, but every response here is built with
  `serde_json::json!` and would need a typed struct first, `Request` and
  `ViewshedRequest` carry their limits only as code, and the multipart
  responses of `/panorama` and `/viewshed` and the event stream of `/progress`
  have to be described by hand. Worth it for all endpoints or none.
- **Caching or precomputation** — every request renders from scratch, which is
  why latency is seconds. Plan the UI around an explicit action with progress
  rather than something firing on map movement.
