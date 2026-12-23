// 把能量球动效页同步进前端 public/orb（构建产物，不入库）。
// 源文件唯一出处：code/agent/assets/soul/，避免两份拷贝漂移。
import { cpSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const src = join(root, "code", "agent", "assets", "soul");
const dst = join(root, "frontend", "public", "orb");
mkdirSync(dst, { recursive: true });
cpSync(join(src, "computer_soul_voice_ui.html"), join(dst, "index.html"));
cpSync(join(src, "vendor"), join(dst, "vendor"), { recursive: true });
console.log("orb synced ->", dst);
