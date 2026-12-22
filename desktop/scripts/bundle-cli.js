// Build on each target OS/architecture. Never copy a developer's home, settings or credentials into the bundle.
// A Node script rather than a shell one: Windows has no sh outside Git Bash. The bundled CLI is the Rust
// binary (web assets embedded); FREEHAND_TARGET cross-builds for a Rust target triple (the matching C
// toolchain for ring/rusqlite must be configured, e.g. CC_<target> and the target linker).
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const root = path.join(__dirname, "..", "..");
const target = process.env.FREEHAND_TARGET || "";
const windows = target ? target.includes("windows") : process.platform === "win32";
const name = windows ? "freehand.exe" : "freehand";
const env = { ...process.env, PATH: `${path.join(os.homedir(), ".cargo", "bin")}${path.delimiter}${process.env.PATH || ""}` };

execFileSync("cargo", ["build", "--release", "-j", "2", ...(target ? ["--target", target] : [])],
  { cwd: root, stdio: "inherit", env, windowsHide: true });

const built = target
  ? path.join(root, "target", target, "release", name)
  : path.join(root, "target", "release", name);
const bundle = path.join(root, "desktop", "runtime", "freehand");
fs.rmSync(bundle, { recursive: true, force: true });
fs.mkdirSync(bundle, { recursive: true });
fs.copyFileSync(built, path.join(bundle, name));
if (!windows) fs.chmodSync(path.join(bundle, name), 0o755);

if (!target) {
  // The bundle must start on its own, and with a home of its own: never the builder's settings.
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "freehand-bundle-"));
  try {
    execFileSync(path.join(bundle, name), ["--version"],
      { stdio: "inherit", env: { ...env, FREEHAND_HOME: home }, windowsHide: true });
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
  }
}
