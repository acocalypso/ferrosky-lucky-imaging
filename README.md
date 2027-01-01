# Lucky imaging for Ferrosky

The air above a telescope never stands still. Lucky imaging takes thousands of very short exposures of
the Moon, the Sun or a planet, so that some of them fall into a calm moment. This plugin for
[Ferrosky](https://github.com/acocalypso/ferrosky) records them as a video. A stacking program such as
AutoStakkert!, PlanetarySystemStacker or Siril then picks the best frames; the plugin itself does not
sort, align or stack.

It is a port of the PINS plugin LuckyCapture by the same author.

## What it does

- Records every frame of the camera as **SER** (raw, with the time of each frame) or as lossless **AVI**
  (FFV1; needs [ffmpeg](https://ffmpeg.org)).
- Reads only a part of the sensor when you want, which gives more frames per second.
- Finds the planet on the sensor and puts that part around it.
- Counts every lost frame and shows it. Nothing is lost silently.
- Shows a preview and the brightness while it records.
- Writes a `.json` and a `.txt` with camera, exposure, times, temperature and lost frames beside the video.
- Stops before the disk is full, and saves the whole frames of a recording that was interrupted.
- Measures the sharpness and finds the best focus with your focuser. You can practise that indoors.
- Adds the step **Record video** to the sequencer.

## Install

Open **Plugins** in the desktop app or the web interface of Ferrosky 0.2.59 or newer, choose **Lucky
imaging** and install it.

## Record a video

1. Connect the camera in Ferrosky and open the page **Lucky imaging** among the plugins.
2. Set exposure, gain and region, and press **Start preview**. The brightest parts should reach about 50
   to 80 %. A planet fits into 640 x 480; the Moon needs a larger region.
   **Find the planet** looks for it on the whole sensor and puts the region around it, with room for bad
   air and some drift. You can also enter your own size and move the region by hand. The region does not
   follow the planet during a recording.
3. Enter the duration and press **Start recording**. A few minutes are enough for a planet, because it
   turns: about 2 minutes for Jupiter, 4 for Mars, 5 for Saturn.
4. The video is in the image folder of your profile. Choose another folder in the settings of the plugin,
   for example a fast USB drive. If that drive is missing, the video goes into the image folder and the
   status says so.

**Lost frames?** The computer or the disk is too slow for the camera. Choose a smaller region, a longer
exposure, a faster drive or SER instead of AVI.

**Few frames per second?** Not every camera driver of Ferrosky has a video mode yet. Without it,
single exposures are repeated, which is much slower. The recording is still complete.

**A power failure?** The unfinished file ends in `.ser.partial`. **Rescue interrupted recordings** copies
its whole frames into a new file `..._recovered.ser` and leaves the old one alone. Up to
about the last two seconds can be missing.

## Focus

1. Start the preview and focus roughly by hand.
2. Open the page **Lucky focus**, choose what you see and press **Apply**.
3. Confirm that the focuser may move, and press **Search now**. It measures several positions around the
   start, moves to the sharpest one and checks it with new pictures. If the result is not clear, it goes
   back to the start and says why.

The focuser never moves further than the longest way you allow, and never during a recording or while a
sequence runs.

> **The Sun:** never point a telescope at the Sun without a filter that is made for it, in front of the
> telescope. The plugin asks for your confirmation, but it cannot check the filter.

**Practise** replaces camera and focuser with a drawn Moon and a focuser that exists only in the computer.
The first search there ends at the edge of its range: move the focuser to the position that the message
names and search again.

## In a sequence

Add the step **Record video**. With **Find the planet first** it puts the region around the planet before it
records; without it the region is in the middle of the sensor. It ends after its duration or number of frames. It fails with a clear text
when there is no camera, too little space or an error while writing, and completes the file when you
stop the sequence. Target and filter of the sequence go into the file name.

## Routes

Below `/api/v1/plugins/lucky-imaging/api`. All need the scope `control`. Errors are problem documents with a
stable `reason`.

| Route | What it does |
| --- | --- |
| GET `/health`, `/capabilities`, `/status` | state, camera and formats, numbers of the session |
| GET, PUT `/settings` | `exposureMs`, `gain`, `offset`, `usbLimit`, `binning`, `region`, `left`, `top` |
| POST `/preview/start` | the same fields; those that are missing stay as they are. `width` and `height` can stand for `region` |
| POST `/region/find` | find the planet and put the region around it |
| POST `/region/middle`, PUT `/region/position` | move the region: to the middle, or to `left` and `top` |
| POST `/recording/start` | also `format`, `durationSeconds`, `frames`, `target`, `filter` |
| POST `/stop` | end preview or recording; answers when the file is complete |
| POST `/recording/recover` | save interrupted recordings |
| POST `/snapshot` | save the preview picture |
| GET `/preview`, `/histogram` | PNG, and the brightness |
| GET `/focus`, `/focus/metrics` | state of the focus page, and all measurements |
| GET, PUT `/focus/settings` | how the focus is measured and searched |
| POST `/focus/auto`, `/focus/move`, `/focus/stop` | search, move by `steps` or to `position`, stop. A real focuser needs `acknowledgeMotion: true`, and for the Sun `solarFilter: true` |
| GET, POST, DELETE `/focus/practice` | the practice scene |

The events `plugin.lucky-imaging.status` and `plugin.lucky-imaging.focus` have the same content as `/status` and
`/focus`, at most four times per second.

## For developers

```sh
cargo test                                    # with ffmpeg on the PATH the videos are decoded too
cargo clippy --all-targets -- -D warnings
cargo test --release speed -- --ignored --nocapture   # frames per second this computer can write
cargo build --release
```

| File | Content |
| --- | --- |
| `src/engine.rs` | runs the camera on a thread of its own and spreads the frames |
| `src/finder.rs` | finds the planet on the whole sensor |
| `src/frame.rs` | frames, pooled buffers and limits by memory |
| `src/ser.rs`, `src/avi.rs` | the writers |
| `src/focus/` | sharpness, search and practice scene |
| `src/routes.rs`, `src/step.rs`, `plugin.toml` | what Ferrosky sees |

One thread receives the frames and never waits. It hands them to the writer thread through a queue of
32 to 256 MiB; when that is full, the frame is lost and counted. Preview and focus take a frame only
when they are idle. After the first seconds a recording allocates nothing.

### Test against a simulator

```sh
ferroskyd --sim --instance luckytest --port 7430 --data-dir ../luckytest

ferrosky plugin keygen ../lucky-imaging.key   # once; keep it outside of the repository
ferrosky plugin pack
ferrosky plugin sign --key ../lucky-imaging.key dist/*.zip      # .tar.gz on Linux and macOS
ferrosky plugin install --url http://127.0.0.1:7430 \
  --archive dist/<archive> --public-key <the line keygen printed>
ferrosky plugin logs lucky-imaging --url http://127.0.0.1:7430
```

Never leave out `--url` here: without it the command goes to your real Ferrosky on port 7420.

An update needs a higher version in `Cargo.toml` **and** `plugin.toml`; then pack, sign and
`ferrosky plugin update lucky-imaging --url http://127.0.0.1:7430 --archive dist/<archive>`.

### Release

1. Store the content of the key file as the repository secret `FERROSKY_PLUGIN_KEY`
   (Settings > Secrets and variables > Actions).
2. Raise the version in `Cargo.toml` and `plugin.toml`.
3. Push a tag such as `v0.1.0`. The workflow builds, packs and signs the plugin for every system and puts the
   files into a GitHub release.
4. `ferrosky plugin catalog-entry` writes the entry for the catalogue. Send it as a pull request to
   [ferrosky-plugins](https://github.com/acocalypso/ferrosky-plugins).

## Licence

[MPL-2.0](LICENSE). Files that were ported from LuckyCapture name their source in the first lines.
