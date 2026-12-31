"use strict";
(() => {
  // desktop/src/active-tile.ts
  function activeTile(data, width, height) {
    const edges = [];
    const color = (x, y) => {
      const i = 4 * (y * width + x), r = data[i], g = data[i + 1], b = data[i + 2];
      return Math.max(r, g, b) >= 100 && Math.max(r, g, b) - Math.min(r, g, b) > 55;
    };
    const similar = (a, b) => Math.abs(data[a] - data[b]) + Math.abs(data[a + 1] - data[b + 1]) + Math.abs(data[a + 2] - data[b + 2]) < 70;
    for (let y = 1; y < height - 1; y++) {
      for (let x = 1; x < width - 1; x++) {
        if (!color(x, y) || color(x, y - 1) && color(x, y + 1)) continue;
        const start2 = x, first = 4 * (y * width + x);
        while (x + 1 < width && similar(first, 4 * (y * width + x + 1))) x++;
        if (x - start2 >= 80 && edges.length < 500) edges.push({ x: start2, y, end: x });
      }
    }
    let found = null;
    for (const top of edges) for (const bottom of edges) {
      const h = bottom.y - top.y, w = top.end - top.x;
      if (h < 48 || h > w * 2 || Math.abs(bottom.x - top.x) > 8 || Math.abs(bottom.end - top.end) > 8) continue;
      const mid = Math.floor((top.x + top.end) / 2);
      const seeds = [-2, -1, 0, 1, 2].map((offset) => top.y + offset).filter((y) => y >= 0 && y < height && color(mid, y)).map((y) => 4 * (y * width + mid));
      const matchesSide = (x) => [0.25, 0.5, 0.75].every((f) => {
        const y = Math.round(top.y + h * f);
        for (let dx = -9; dx <= 9; dx++) if (x + dx >= 0 && x + dx < width && seeds.some((seed) => similar(seed, 4 * (y * width + x + dx)))) return true;
        return false;
      });
      if (!matchesSide(top.x) || !matchesSide(top.end)) continue;
      if (found && (Math.abs(found.x - top.x) > 10 || Math.abs(found.y - top.y) > 10 || Math.abs(found.height - h) > 10)) return null;
      found = { x: top.x, y: top.y, width: w, height: h };
    }
    return found;
  }

  // desktop/src/modules/transcriptions/speaker-view.ts
  var sizeOf = (frame) => frame instanceof HTMLVideoElement ? { width: frame.videoWidth, height: frame.videoHeight } : frame;
  var SpeakerView = class {
    constructor(bridge) {
      this.bridge = bridge;
    }
    video;
    still = false;
    generation = 0;
    last = 0;
    lastRead = 0;
    signature = 0;
    talking = false;
    busy = false;
    selecting = false;
    region;
    dismissPicker;
    async start(instruction, still = false, tab = false) {
      this.stop();
      const generation2 = this.generation;
      if (still) {
        this.still = true;
        if (instruction) {
          this.selecting = true;
          const frame = await this.getStill();
          try {
            if (generation2 === this.generation) this.pickRegion(frame, instruction);
          } finally {
            frame.close();
          }
        }
        return;
      }
      const options = tab ? { audio: false, video: { displaySurface: "browser", frameRate: 3 }, selfBrowserSurface: "exclude", surfaceSwitching: "exclude", monitorTypeSurfaces: "exclude" } : { audio: false, video: { frameRate: 3 } };
      const stream = await navigator.mediaDevices.getDisplayMedia(options);
      const track = stream.getVideoTracks()[0];
      const unavailable = () => {
        const surface = track?.getSettings().displaySurface;
        if (!tab) return !track || surface === "monitor";
        const info = track?.getCaptureHandle?.();
        return surface !== "browser" || info?.origin === "https://meet.google.com" || /google meet|meet\.google\.com|\bmeet\s*[-–]\s*[a-z]{3}-[a-z]{4}-[a-z]{3}/i.test(track?.label ?? "");
      };
      if (unavailable()) {
        stream.getTracks().forEach((t) => t.stop());
        throw new Error("Unavailable capture surface");
      }
      if (generation2 !== this.generation) {
        stream.getTracks().forEach((t) => t.stop());
        return;
      }
      const video = this.video = document.createElement("video");
      video.muted = true;
      video.srcObject = stream;
      await video.play();
      if (generation2 !== this.generation) return;
      if (tab) track?.addEventListener("capturehandlechange", () => {
        if (generation2 === this.generation && unavailable()) {
          this.stop();
          this.bridge.visualFailed();
        }
      });
      stream.getVideoTracks()[0]?.addEventListener("ended", () => {
        if (generation2 === this.generation) {
          this.stop();
          this.bridge.visualFailed();
        }
      });
      if (instruction) this.pickRegion(video, instruction);
    }
    markRegion(instruction) {
      if (this.video?.videoWidth && !this.selecting) this.pickRegion(this.video, instruction, false);
    }
    async getStill() {
      const pixels = await this.bridge.speakerStill();
      if (!pixels) throw new Error("Selected window unavailable");
      return createImageBitmap(new Blob([pixels], { type: "image/png" }));
    }
    pickRegion(video, instruction, stopOnCancel = true) {
      this.selecting = true;
      const note = document.createElement("p"), preview = document.createElement("canvas");
      const picker = document.createElement("section");
      note.textContent = instruction;
      const size = sizeOf(video);
      preview.width = size.width;
      preview.height = size.height;
      const ctx = preview.getContext("2d");
      ctx.drawImage(video, 0, 0);
      const frame = ctx.getImageData(0, 0, preview.width, preview.height);
      const close = () => {
        this.selecting = false;
        this.dismissPicker = void 0;
        picker.remove();
        window.removeEventListener("keydown", cancel);
        this.bridge.regionDone();
      };
      const cancel = (event) => {
        if (event.key === "Escape") {
          if (stopOnCancel) this.stop();
          else close();
        }
      };
      window.addEventListener("keydown", cancel);
      const point = (e) => {
        const box = preview.getBoundingClientRect();
        return { x: Math.min(1, Math.max(0, (e.clientX - box.left) / box.width)), y: Math.min(1, Math.max(0, (e.clientY - box.top) / box.height)) };
      };
      preview.onpointerdown = (event) => {
        const from = point(event);
        preview.setPointerCapture(event.pointerId);
        preview.onpointermove = (moved) => {
          const to = point(moved);
          ctx.putImageData(frame, 0, 0);
          ctx.lineWidth = Math.max(2, preview.width / 320);
          ctx.strokeStyle = "#2cdafa";
          ctx.strokeRect(from.x * preview.width, from.y * preview.height, (to.x - from.x) * preview.width, (to.y - from.y) * preview.height);
        };
        preview.onpointerup = (end) => {
          preview.onpointermove = null;
          ctx.putImageData(frame, 0, 0);
          const to = point(end), w = Math.abs(to.x - from.x), h = Math.abs(to.y - from.y);
          if (w * preview.width < 16 || h * preview.height < 8 || h > 0.35) return;
          this.region = { x: Math.min(from.x, to.x), y: Math.min(from.y, to.y), w, h };
          close();
        };
      };
      this.dismissPicker = close;
      picker.append(note, preview);
      document.body.append(picker);
    }
    stop() {
      this.dismissPicker?.();
      this.selecting = false;
      this.region = void 0;
      this.still = false;
      this.generation++;
      const video = this.video;
      this.video = void 0;
      if (video) {
        video.srcObject?.getTracks().forEach((t) => t.stop());
        video.srcObject = null;
      }
      this.talking = false;
      this.lastRead = 0;
    }
    sample(level) {
      const active = level > 1e-3, onset = active && !this.talking;
      this.talking = active;
      const video = this.video, now = Date.now();
      if (this.selecting || !active || !this.still && !video?.videoWidth || this.busy || now - this.last < (onset ? 150 : 900)) return;
      this.last = now;
      const generation2 = this.generation;
      if (onset) this.lastRead = 0;
      this.busy = true;
      const sample = async () => {
        const frame = video ?? await this.getStill();
        try {
          if (generation2 === this.generation) await this.inspect(frame, now, generation2);
        } finally {
          if (frame instanceof ImageBitmap) frame.close();
        }
      };
      void sample().catch(() => {
        if (generation2 === this.generation) {
          this.stop();
          this.bridge.visualFailed();
        }
      }).finally(() => {
        this.busy = false;
      });
    }
    async inspect(video, at, generation2) {
      const canvas = document.createElement("canvas");
      const { width, height } = sizeOf(video);
      canvas.width = Math.min(900, width);
      const scale = width / canvas.width;
      canvas.height = Math.max(1, Math.round(height / scale));
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      ctx.drawImage(video, 0, 0, canvas.width, canvas.height);
      const tile = activeTile(ctx.getImageData(0, 0, canvas.width, canvas.height).data, canvas.width, canvas.height);
      if (this.region) {
        const { x, y, w, h } = this.region;
        const sourceWidth = Math.max(1, w * width), sourceHeight = Math.max(1, h * height);
        canvas.width = Math.min(900, Math.round(sourceWidth * 2));
        canvas.height = Math.min(256, Math.round(sourceHeight * 2));
        ctx.drawImage(video, x * width, y * height, sourceWidth, sourceHeight, 0, 0, canvas.width, canvas.height);
      } else if (tile) {
        const h = Math.min(52, Math.round(tile.height / 3));
        canvas.width = Math.min(640, Math.round(tile.width * scale * 0.9));
        canvas.height = Math.ceil(h * scale);
        ctx.drawImage(
          video,
          (tile.x + 3) * scale,
          (tile.y + tile.height - h - 5) * scale,
          canvas.width,
          canvas.height,
          0,
          0,
          canvas.width,
          canvas.height
        );
      }
      const pixels = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
      let signature = 2166136261;
      for (let index = 0; index < pixels.length; index += 16) signature = Math.imul(signature ^ pixels[index] >> 4, 16777619);
      if (signature === this.signature && at - this.lastRead < 1e4) return;
      this.signature = signature;
      this.lastRead = at;
      const blob = await new Promise((resolve) => canvas.toBlob(resolve, "image/png"));
      if (!blob || blob.size > 3e6 || generation2 !== this.generation) return;
      await this.bridge.speakerFrame(at, Boolean(tile || this.region), await blob.arrayBuffer());
    }
  };

  // desktop/src/modules/transcriptions/speaker-tab-page.ts
  var button = (id) => document.getElementById(id);
  var start = button("start");
  var mark = button("region");
  var stop = button("stop");
  var status = document.getElementById("status");
  var events;
  var lease = "";
  var generation = 0;
  function finish(message, expired = false) {
    generation++;
    events?.close();
    events = void 0;
    lease = "";
    view.stop();
    mark.hidden = stop.hidden = true;
    start.hidden = false;
    start.disabled = expired;
    status.textContent = message;
  }
  var view = new SpeakerView({
    speakerStill: async () => null,
    regionDone: () => {
    },
    visualFailed: () => finish(status.dataset.stopped),
    async speakerFrame(at, tile, image) {
      if (!lease) return;
      const current = generation;
      const response = await fetch(`frame?at=${at}&tile=${tile ? 1 : 0}`, {
        method: "POST",
        headers: { "Content-Type": "image/png", "X-Hub-Session": lease },
        body: image
      });
      if (!response.ok && response.status !== 429 && current === generation) {
        finish(response.status === 503 ? status.dataset.ocr : status.dataset.ended, response.status !== 503);
      }
    }
  });
  start.onclick = async () => {
    const current = ++generation;
    start.disabled = true;
    try {
      await view.start(void 0, false, true);
      if (current !== generation) return;
      events = new EventSource("events");
      events.addEventListener("ready", (event) => {
        lease = event.data;
        start.hidden = true;
        mark.hidden = stop.hidden = false;
        status.textContent = status.dataset.sharing;
      });
      events.onmessage = (event) => {
        const [level, at] = event.data.split(" ");
        if (Math.abs(Date.now() - Number(at)) < 1500) view.sample(level === "1" ? 1 : 0);
      };
      events.onerror = () => finish(lease ? status.dataset.ended : status.dataset.busy, true);
    } catch {
      if (current === generation) finish(status.dataset.fallback);
    }
  };
  mark.onclick = () => view.markRegion(status.dataset.mark);
  stop.onclick = () => finish(status.dataset.stopped);
  window.addEventListener("pagehide", () => finish(status.dataset.stopped));
})();
