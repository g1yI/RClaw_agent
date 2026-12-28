/** ask_user 待应答卡片（docs/ask-user-design.md v3 §5）：渲染一轮提问的全部题目。
 *
 *  数据来自 `ask_user_pending` 广播事件 / pending_list 快照（question_id 是唯一键）；
 *  提交 = `ask_user_resolve`（chat 归属核对 + 强校验在 runtime 侧，失败保留可重试）。
 *  五态中的 pending 在此组件内表达；answered/timed_out/cancelled/aborted 由
 *  Settled 事件移除条目（历史回放走转录工具行，不进本组件）。
 */
import { useEffect, useRef, useState } from "react";

import type { AskAnswer, AskQuestion } from "../lib/api.ts";
import { useBackClose } from "../lib/backNav";

export interface AskUserCardProps {
  questionId: string;
  chatId: string;
  questions: AskQuestion[];
  deadlineEpochMs: number;
  allowDialog: boolean;
  /** 提交（App 层转 api.askUserResolve；成功后由事件/快照移除条目）。 */
  onSubmit: (questionId: string, chatId: string, answers: AskAnswer[]) => Promise<void>;
}

function isExpired(deadlineEpochMs: number): boolean {
  return Date.now() >= deadlineEpochMs;
}

/** 单题组件：单选 chips / 多选勾选 / Other 自由输入（互斥规则与 runtime 校验一致）。
 *  P2-02：输入框只在 allowFreeText 时渲染；单选下打字清掉已选项、点选项清掉
 *  文本（两态互斥），多选可组合。R3-P3-03：多选「已作答但全部取消」时给显式
 *  空集提交动作——区分「未作答」（不可提交）与「已确认空集」（提交 selected: []）。 */
function QuestionBlock({
  index,
  question,
  draft,
  hasDraft,
  emptyConfirmed,
  onDraftChange,
  onConfirmEmpty,
}: {
  index: number;
  question: AskQuestion;
  draft: AskAnswer;
  /** 用户是否已对该题作答过（动过选项/输入框）；未作答不提供空集提交。 */
  hasDraft: boolean;
  emptyConfirmed: boolean;
  onDraftChange: (answer: AskAnswer) => void;
  onConfirmEmpty: () => void;
}) {
  const freeTextUsed = (draft.other ?? "").trim().length > 0;
  const emptyEligible =
    question.multiSelect &&
    hasDraft &&
    draft.selected.length === 0 &&
    !freeTextUsed;
  return (
    <div className="space-y-1.5">
      <div className="flex items-center gap-1.5">
        <span className="rounded bg-indigo-500/15 px-1.5 py-0.5 text-[10px] text-indigo-300">
          {question.header}
        </span>
        <span className="text-xs font-medium text-gray-100">{question.question}</span>
      </div>
      {question.multiSelect && (
        <div className="text-[10px] text-gray-500">可多选</div>
      )}
      <div className="space-y-1">
        {question.options.map((option) => {
          const checked = draft.selected.includes(option.value);
          return (
            <button
              key={option.value}
              onClick={() => {
                if (question.multiSelect) {
                  const selected = checked
                    ? draft.selected.filter((value) => value !== option.value)
                    : [...draft.selected, option.value];
                  onDraftChange({ ...draft, selected });
                  return;
                }
                // 单选：点选项清掉 other（二者互斥，与 runtime 校验同口径）。
                onDraftChange({ selected: [option.value], other: undefined });
              }}
              title={option.description || undefined}
              className={
                checked
                  ? "flex w-full items-start gap-2 rounded-lg border border-indigo-500/60 bg-indigo-500/10 px-2.5 py-1.5 text-left text-xs text-gray-100 transition"
                  : "flex w-full items-start gap-2 rounded-lg border border-[#2a2f3a] bg-[#10141c] px-2.5 py-1.5 text-left text-xs text-gray-300 transition hover:border-indigo-500/40 hover:bg-[#1a1f29]"
              }
            >
              <span
                className={
                  question.multiSelect
                    ? `mt-0.5 flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded border ${
                        checked ? "border-indigo-400 bg-indigo-500/30" : "border-gray-600"
                      }`
                    : `mt-0.5 flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-full border ${
                        checked ? "border-indigo-400" : "border-gray-600"
                      }`
                }
              >
                {checked && <span className="h-1.5 w-1.5 rounded-full bg-indigo-400" />}
              </span>
              <span className="min-w-0 flex-1">
                <span className="block">{option.label}</span>
                {option.description && (
                  <span className="mt-0.5 block text-[10px] leading-snug text-gray-500">
                    {option.description}
                  </span>
                )}
              </span>
            </button>
          );
        })}
      </div>
      {question.allowFreeText && (
        <>
          <input
            value={draft.other ?? ""}
            onChange={(e) =>
              onDraftChange({
                // 单选：输入自由文本即清掉已选项（互斥，与 runtime 校验同口径）；
                // 多选保留可组合语义。
                ...draft,
                other: e.target.value,
                selected: question.multiSelect ? draft.selected : [],
              })
            }
            placeholder="Other——自由输入（避免输入凭据/密钥；请到设置页配置）"
            maxLength={1000}
            className="w-full rounded-lg border border-[#2a2f3a] bg-[#10141c] px-2.5 py-1.5 text-xs text-gray-200 outline-none focus:border-indigo-500/50"
          />
          {!question.multiSelect && (
            <div className="text-[10px] text-gray-600">
              {freeTextUsed ? "将以自由文本应答（已选选项会被清掉）" : "单选：点选项或填写 Other"}
            </div>
          )}
        </>
      )}
      {/* R3-P3-03：多选空集的显式提交——后端允许多选为空，但「选中又全部取消」
          与「未作答」在草稿上同形，必须由用户显式确认空集才能提交。 */}
      {emptyEligible && (
        emptyConfirmed ? (
          <div className="text-[10px] text-gray-500">已确认空选（以上均不适用）</div>
        ) : (
          <button
            onClick={onConfirmEmpty}
            className="self-start text-left text-[10px] text-indigo-300 transition hover:text-indigo-200"
          >
            以上均不适用——按空选择提交
          </button>
        )
      )}
      <span className="hidden">{index}</span>
    </div>
  );
}

export default function AskUserCard({
  questionId,
  chatId,
  questions,
  deadlineEpochMs,
  allowDialog,
  onSubmit,
}: AskUserCardProps) {
  // 草稿/确认的变更统一入口：改选项或自由文本即清本题空集确认（R4-P3-01：
  // 「确认空集 → 再选再取消」必须重新确认，确认位不得沿用）。
  const changeDraft = (index: number, answer: AskAnswer) => {
    setDrafts((prev) => {
      const next = [...prev];
      next[index] = answer;
      return next;
    });
    setEmptyConfirmed((prev) => {
      if (!prev[index]) return prev;
      const next = [...prev];
      next[index] = false;
      return next;
    });
  };
  // 每题一份草稿（对齐 questions 顺序；undefined = 尚未作答）。
  const [drafts, setDrafts] = useState<(AskAnswer | undefined)[]>(
    () => questions.map(() => undefined),
  );
  // 多选题的空集确认（R3-P3-03）：题目序 → 用户已显式确认「全不适用」。
  const [emptyConfirmed, setEmptyConfirmed] = useState<boolean[]>(
    () => questions.map(() => false),
  );
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);
  // 过期判定按墙上时钟（P2-07：useMemo 只依赖 deadline，时间经过不会刷新——
  // 挂载期间每秒重算一次，卡片在屏时才有这个成本）。
  const [, setClockTick] = useState(0);
  useEffect(() => {
    const timer = window.setInterval(() => setClockTick((v) => v + 1), 1000);
    return () => window.clearInterval(timer);
  }, []);
  const expired = isExpired(deadlineEpochMs);
  const [showDialog, setShowDialog] = useState(
    () => questions.length === 1 && questions[0].dialog === true && !expired,
  );
  const dialog = useRef<HTMLDialogElement>(null);
  const modal = showDialog && allowDialog && !expired;
  useBackClose(modal, () => setShowDialog(false));
  useEffect(() => {
    const node = dialog.current;
    if (!node) return;
    if (!node.showModal) {
      setShowDialog(false);
      return;
    }
    node.showModal();
    return () => node.close();
  }, [modal]);
  const allAnswered = drafts.every((draft, index) => {
    const question = questions[index];
    if (draft === undefined) return false;
    const other = (draft.other ?? "").trim();
    const picked = draft.selected.length + (other ? 1 : 0);
    // R3-P3-03：多选「已作答但零选择」= 显式确认过空集才算答完。
    if (question.multiSelect) {
      return picked > 0 || emptyConfirmed[index];
    }
    return picked === 1;
  });

  const submit = async () => {
    if (submitting) return;
    setSubmitting(true);
    setSubmitError(null);
    try {
      const answers = questions.map((question, index) => {
        const draft = drafts[index];
        const other = (draft?.other ?? "").trim();
        return {
          selected: draft?.selected ?? [],
          other: other.length > 0 ? other : undefined,
        };
      });
      await onSubmit(questionId, chatId, answers);
      // 成功的条目移除由 Settled 事件驱动；此处不提前清（事件同帧到达）。
    } catch (error) {
      setSubmitError(String(error));
    } finally {
      setSubmitting(false);
    }
  };

  const card = (
    <div
      data-ask-user-card
      className="rounded-xl border border-indigo-500/40 bg-[#141821] p-3 shadow-lg"
    >
      <div className="mb-2 flex items-center gap-1.5">
        <span className="text-xs font-semibold text-indigo-300">❓ 需要你的输入</span>
        {expired && <span className="text-[10px] text-amber-400/80">（已过时限）</span>}
        <span className="ml-auto text-[10px] text-gray-600">模型正在等待你的应答</span>
      </div>
      {/* 题组限高自滚动（P1-16）：4 题 × 4 选项 + 长题面能把提交按钮推出屏幕，
          与相邻计划卡/队列同区的既有约束对齐。 */}
      <div className="max-h-[40dvh] space-y-3 overflow-y-auto">
        {questions.map((question, index) => (
          <QuestionBlock
            key={`${questionId}-${index}`}
            index={index}
            question={question}
            draft={drafts[index] ?? { selected: [], other: undefined }}
            hasDraft={drafts[index] !== undefined}
            emptyConfirmed={emptyConfirmed[index]}
            onDraftChange={(answer) => changeDraft(index, answer)}
            onConfirmEmpty={() => {
              setEmptyConfirmed((prev) => {
                const next = [...prev];
                next[index] = true;
                return next;
              });
            }}
          />
        ))}
      </div>
      {submitError && (
        <div className="mt-2 rounded-lg border border-red-500/40 bg-red-500/10 px-2.5 py-1.5 text-[11px] text-red-300">
          {submitError}
        </div>
      )}
      <button
        onClick={() => void submit()}
        disabled={submitting || !allAnswered}
        title={allAnswered ? undefined : "请先完成全部题目"}
        className="mt-2 w-full rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:cursor-not-allowed disabled:opacity-40"
      >
        {submitting ? "提交中…" : "提交应答"}
      </button>
      {modal && (
        <button
          className="mt-1 w-full py-1.5 text-xs text-gray-400"
          onClick={() => setShowDialog(false)}
        >
          稍后在会话中选择
        </button>
      )}
    </div>
  );
  if (!modal) return card;
  return (
    <dialog
      ref={dialog}
      aria-label={questions[0].header}
      className="m-auto w-[min(26rem,92vw)] rounded-xl bg-transparent p-0 backdrop:bg-black/50"
      onCancel={() => setShowDialog(false)}
    >
      {card}
    </dialog>
  );
}
