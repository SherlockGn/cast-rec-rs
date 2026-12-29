# cast-rec-rs

A fake TV on your PC. The phone casts to it, the real media URL is
captured, and ffmpeg saves the video to disk. A web page shows what is
downloading right now, what is live, and what has been saved, with a
download button for every finished file.

One executable, no installer, no GUI, no Python.

## What it speaks

| Protocol | Port | Purpose |
|---|---|---|
| DLNA (SSDP + UPnP) | 9090/tcp, 1900/udp | The path WeChat, Douyin and Bilibili use. `SetAVTransportURI` carries the media URL. |
| AirPlay | 9091/tcp, 5353/udp | Makes the device show up in AirPlay pickers and captures a URL if the client sends one. |
| Web UI | 45871/tcp | The page, the JSON state endpoint, and the file downloads. |

Google Cast is **not** implemented.

## Requirements

* Windows (builds on Linux and macOS too)
* `ffmpeg` on the machine. It is looked up in `PATH`, in `CASTREC_FFMPEG`,
  in `%USERPROFILE%\Documents\ffmpeg*\bin`, in scoop, WinGet and the usual
  system folders, or you can point at it with `--ffmpeg`.

## Build

The build needs the GNU toolchain and MSYS2 on the PATH:

```bash
export PATH="$USERPROFILE/.cargo/bin:$USERPROFILE/AppData/Local/msys64/mingw64/bin:$PATH"
cargo build --release
```

The result is `target/release/cast-rec-rs.exe` (copied to `cast-rec.exe`
in the project root).

## Run

Double click `start.cmd`, or:

```bash
./cast-rec.exe
```

Then open the page it prints, or go to <http://192.168.31.157:45871> from
the phone (same Wi-Fi). The phone app then shows `NekoTV` in its cast
list.

### Options

```
--name <name>          device name shown in the cast list (default NekoTV)
--out <dir>            where videos are saved (default ./downloads)
--ffmpeg <path>        path to the ffmpeg executable
--web-port <port>      port of the web page (default 45871)
--dlna-port <port>     port of the DLNA receiver (default 9090)
--airplay-port <port>  port of the AirPlay receiver (default 9091)
--ip <addr>            LAN address of this machine (detected if unset)
--referer <header>     Referer header for the ffmpeg request
--user-agent <ua>      User-Agent header for the ffmpeg request
--no-airplay           start with AirPlay disabled (can be enabled from the page)
-h, --help             show the help
```

## The web page

The page polls `/api/state` once a second and renders whatever the server
returns. All state lives on the server, so reloading the page never loses
or duplicates anything -- it is the same view every time.

The header has one **Casting** toggle that turns both cast sources (DLNA
and AirPlay) on or off together. Turning them off sends `ssdp:byebye` / mDNS
goodbye, stops answering discovery, and closes the listeners so the phone no
longer sees the device. Turning it on again starts the responders and
advertises the device again.

Three sections:

* **Current downloads** -- running jobs with a progress bar, percentage,
  size and speed.
* **Live streams** -- jobs without a known duration. They show how long
  they have been recording, and a **Stop** button.
* **Downloaded** -- everything in the output folder, newest first, including
  files from earlier runs. Each has a thumbnail (generated once with ffmpeg
  and cached in `.thumbs/`) and a **Download** button that serves the file
  from the local disk. Click the thumbnail or the file name to watch it in
  a player right on the page (served with byte-range support so seeking
  works). The **Clear all** button deletes every finished file
  in the folder (files of running jobs are kept).

Everything is saved as `.mp4`, whatever the source container was. Stopping
a recording asks ffmpeg to quit gracefully so the mp4 index is written and
the file is playable.

The page is a PWA: it ships a web app manifest and icons (`icon-192.png`,
`icon-512.png`, `icon-maskable-512.png`, `apple-touch-icon.png`), so the
browser can install it to the home screen or desktop. There is
deliberately no service worker, so the app always needs the server on the
LAN to be reachable.

The JSON behind it:

```
GET  /api/state          the whole state as JSON
POST /api/stop/<id>      stop a running job
POST /api/clear          delete all finished files in the output folder
POST /api/sources/<dlna|airplay>/enable    enable a cast source
POST /api/sources/<dlna|airplay>/disable   disable a cast source
GET  /thumb/<name>       JPEG thumbnail of a finished file
GET  /video/<name>       play a finished file inline (byte ranges supported)
GET  /download/<id>      download a finished file
GET  /download/<name>    download a finished file by name
GET  /manifest.webmanifest, /icon-192.png, /icon-512.png,
     /icon-maskable-512.png, /apple-touch-icon.png   PWA assets
```

## Downloads

Releases are built by CI on every push. The download link stays the same:

<https://github.com/SherlockGn/cast-rec-rs/releases/latest/download/cast-rec.exe>

## Device identity

`.state/` next to the executable holds the device UDN (and the AirPlay
identifier when the real MAC is not available). A DLNA client keys its
device list on the UDN, so this file must survive restarts, otherwise the
phone ends up with two entries of the same name.

## Notes and limits

* **DRM / paid video cannot be decrypted.** WeChat hands out plain links,
  so those work; encrypted streams do not.
* **A live stream has no length**, so it is recorded until you press
  Stop.
* **AirPlay pairing (HAP) is not implemented.** The receiver answers
  `/play` and `/action`, but an iOS client that insists on AirPlay 2
  pairing will not get a stream. DLNA is the working path and is what
  WeChat uses.
* **The firewall has to allow incoming connections** on 9090, 9091 and
  45871. The first start asks for permission.

## Files

| File | Purpose |
|---|---|
| `src/main.rs` | startup, options, device identity |
| `src/sources.rs` | runtime enable/disable of the DLNA and AirPlay sources |
| `src/ssdp.rs` | DLNA discovery (M-SEARCH, NOTIFY alive, byebye) |
| `src/dlna.rs` | device description, service descriptions, SOAP actions |
| `src/airplay.rs` | mDNS records and the AirPlay HTTP endpoints |
| `src/web.rs` | web page, JSON state, file downloads |
| `src/manager.rs` | the job list the page renders |
| `src/ffmpeg.rs` | finding ffmpeg, running it, parsing progress |
| `src/http.rs` | the small HTTP/1.1 server all three services use |
| `web/index.html` | the page, embedded into the binary at build time |
