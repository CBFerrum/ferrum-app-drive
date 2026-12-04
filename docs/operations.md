# Operating Drive

What an operator sets for the parts of Drive that need something beside the server. Every one is optional: without it that
part says so and the rest of Drive works.

## The file helpers' sandbox

Drive reads files it did not write (PDFs, Office files, pictures, videos) only inside the platform's file helpers: a
separate process the operator wraps in a sandbox command (the platform's setting for it). Without that setting Drive makes
no words, thumbnails, previews or converted files; each is marked skipped with the reason, the upload itself is not
affected, and what was skipped is made once the sandbox is set (Drive asks again every hour).

## Video in Drive

Setting `ffmpeg` (`FERRUM_DRIVE_FFMPEG`): the path of an `ffmpeg` program, with `ffprobe` beside it. With it Drive makes a
poster (one frame), a web copy (H.264 and AAC, at most 1280 pixels wide) and subtitles (WebVTT) of videos.

- ffmpeg reads hostile bytes, so it runs inside the same sandbox command as the file helpers, and is skipped without one.
  Memory and processor limits are the sandbox's: the sandbox must let ffmpeg be read and executed, and give it a scratch
  directory (`{dir}` in the sandbox command is that directory, `{program}` the program).
- Every replica that makes videos needs the program (a job is taken by any replica). The distribution's `ffmpeg` package in
  an image of your own is enough:
  `FROM ghcr.io/cbferrum/ferrum:<tag>` and `RUN apt-get update && apt-get install -y ffmpeg`.
- Drive runs one video job at a time on a replica; a video up to 3 hours and 2 GiB is read, a web copy is at most 1 GiB.
- Without the setting the video kinds are skipped with "video processing is not set up"; a video keeps its icon.

## Text recognition

Setting `ocr_url` (`FERRUM_DRIVE_OCR_URL`): the address of a Tika-compatible server with text recognition (Apache Tika with
Tesseract, the `apache/tika` `-full` image), as the server reaches it, on a private network. A PDF whose text layer is
(nearly) empty is sent to it whole (at most 200 pages and 100 MB) and the words that come back are what search finds.

- Each scanned PDF's bytes leave the server for that service: run it where you would run any service that handles your files.
- A sandbox workspace never calls it. An answer of 5xx is tried again; 4xx ends that file as "could not be read".
- Without the setting a scan stays found by its name alone.

## WebDAV

Drive is mounted at `https://<host>/api/dav/drive/` with HTTP Basic: the person's email and an app password of scope `dav`
(made under Settings, App passwords). It lists `My Drive`, `Shared with me` and `Team folders`. Windows needs https; its
client limits a file to 50 MB unless `FileSizeLimitInBytes` is raised. Deleting over WebDAV puts the item in Drive's trash.
Files are limited by the setting `max_file_mb`; a folder of more than 10,000 entries cannot be listed. The litmus suite
(`litmus http://<host>/api/dav/drive/ <email> <app-password>`) is a manual check.
