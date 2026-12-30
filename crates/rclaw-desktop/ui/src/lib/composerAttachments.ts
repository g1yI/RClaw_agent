import type { AttachmentInput } from "./api";

// 系统分享、录制视频引用工作区原件。普通上传和文档转发携带选择时的身份，发送前复核。
export type DraftAttachment = { rel: string; name: string; abs?: string } & (
  | { workspace: true; identity?: never }
  | { workspace?: false; identity: AttachmentInput }
);

export function workspaceAttachment(rel: string): DraftAttachment {
  const leaf = rel.split("/").pop() || rel;
  return { rel, name: leaf.replace(/^\d{13}-(?=.)/, ""), workspace: true };
}

// 只在签票前拼接原生分享协议。正文始终可自由编辑，不把用户输入的路径当成附件。
export function prepareAttachments(body: string, files: DraftAttachment[]) {
  const lines: string[] = [];
  const structured: AttachmentInput[] = [];
  for (const file of files) {
    if (file.workspace) lines.push(`[附件] ${file.rel}（已放入 agent 工作区）`);
    else structured.push(file.identity);
  }
  // 保留引文与斜杠命令的开头，历史回填后也不能让同步端把引文路径当附件。
  const text = [body, lines.join("\n")].filter(Boolean).join("\n\n");
  return { text, structured };
}

// 预览和清稿前检查选中的版本，实际投递仍由后端按原身份复核。
export async function verifyAttachments(
  files: DraftAttachment[],
  probe: (paths: string[]) => Promise<AttachmentInput[]>,
) {
  const selected = files.filter((file) => !file.workspace);
  if (!selected.length) return;
  const current = await probe(selected.map((file) => file.rel));
  selected.forEach(({ identity, name }, i) => {
    const actual = current[i];
    if (!actual || actual.rel_path !== identity.rel_path ||
        actual.size !== identity.size || actual.sha256 !== identity.sha256) {
      throw new Error(`附件「${name}」已变化，请移除后重新选择`);
    }
  });
}

export function previewKind(file: DraftAttachment) {
  const mime = file.identity?.mime;
  if (mime?.startsWith("image/") || /\.(?:png|jpe?g|gif|webp)$/i.test(file.rel)) return "image";
  if (mime?.startsWith("video/") || /\.(?:mp4|webm|m4v|mov)$/i.test(file.rel)) return "video";
  return "file";
}
