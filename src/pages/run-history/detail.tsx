import { ArrowLeft, ChevronDown, Trash2 } from "lucide-react";
import { type ReactElement, useEffect, useState } from "react";
import { RichDescription } from "../../components/RichDescription";
import { formatDateTime } from "../../components/ScheduleEntryCard";
import { readRunHistory } from "../../lib/api";
import { localizeRunEvent, useTranslation } from "../../lib/i18n";
import type { RunHistoryDateGroup } from "../../lib/runHistory";
import {
  extractPipelineTransitions,
  formatBytes,
  formatDuration,
  isTerminalEvent,
  runDurationMs,
  runEventCategory,
  runOutcome,
  runTasks,
} from "../../lib/runHistory";
import type { RunEvent, RunHistoryEntry } from "../../lib/types";
import { CATEGORY_KEYS, OUTCOME_KEYS, OUTCOME_TONES } from "./keys";

export function RunHistoryDayAccordion({
  group,
  onSelect,
  onRemove,
}: {
  group: RunHistoryDateGroup;
  onSelect: (entry: RunHistoryEntry) => void;
  onRemove: (entry: RunHistoryEntry) => void;
}) {
  const { t, language } = useTranslation();
  const [open, setOpen] = useState(
    group.entries.some(
      (entry) =>
        new Date(entry.startedAtUnixMs).toDateString() ===
        new Date().toDateString(),
    ),
  );
  const timeFormat = new Intl.DateTimeFormat(
    language === "zh" ? "zh-CN" : "en-US",
    { timeStyle: "short" },
  );

  return (
    <section className="overflow-hidden rounded-md border border-line bg-raised">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
        className="flex w-full cursor-pointer items-center justify-between gap-2 p-card text-left transition-colors hover:bg-surface-muted focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
      >
        <span className="min-w-0">
          <span className="block truncate font-medium">{group.label}</span>
          <span className="block text-sm text-ink-muted">
            {t("runHistoryRunCount", { count: group.entries.length })}
          </span>
        </span>
        <ChevronDown
          size="1.25rem"
          className={`flex-none text-ink-muted transition-transform ${open ? "rotate-180" : ""}`}
        />
      </button>
      {open ? (
        <ul className="divide-y divide-line border-t border-line">
          {group.entries.map((entry) => (
            <li key={entry.executionId}>
              <div className="flex items-center gap-2 p-3 transition-colors hover:bg-surface-muted">
                <button
                  type="button"
                  onClick={() => onSelect(entry)}
                  className="min-w-0 flex-1 cursor-pointer text-left focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
                >
                  <p className="truncate font-medium">
                    {timeFormat.format(new Date(entry.startedAtUnixMs))}
                  </p>
                  <p className="text-sm text-ink-muted">
                    {t("runHistoryTaskCount", { count: entry.taskCount })} ·{" "}
                    {formatBytes(entry.sizeBytes)}
                  </p>
                </button>
                <button
                  type="button"
                  aria-label={t("runHistoryDelete")}
                  title={t("runHistoryDelete")}
                  onClick={() => onRemove(entry)}
                  className="flex size-8 flex-none cursor-pointer items-center justify-center rounded-md text-error transition-colors hover:bg-error/10 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
                >
                  <Trash2 size="1rem" />
                </button>
              </div>
            </li>
          ))}
        </ul>
      ) : null}
    </section>
  );
}

export function RunHistoryDetail({
  entry,
  onBack,
}: {
  entry: RunHistoryEntry;
  onBack: () => void;
}) {
  const { t, language } = useTranslation();
  const [events, setEvents] = useState<RunEvent[]>();
  const [failed, setFailed] = useState(false);
  const [expandedKey, setExpandedKey] = useState<string>();

  useEffect(() => {
    let cancelled = false;
    setEvents(undefined);
    setFailed(false);
    setExpandedKey(undefined);
    readRunHistory(entry.executionId)
      .then((loaded) => {
        if (!cancelled) setEvents(loaded);
      })
      .catch(() => {
        if (!cancelled) setFailed(true);
      });
    return () => {
      cancelled = true;
    };
  }, [entry.executionId]);

  if (events === undefined) {
    return failed ? (
      <MissingRecord onBack={onBack} />
    ) : (
      <div aria-hidden className="space-y-4" />
    );
  }
  if (events.length === 0) {
    return <MissingRecord onBack={onBack} />;
  }

  const terminal = events.filter(isTerminalEvent).at(-1);
  const tasks = runTasks(events);
  const outcome = runOutcome(events);

  return (
    <div className="space-y-card-gap">
      <header className="flex items-center gap-2">
        <button
          type="button"
          onClick={onBack}
          aria-label={t("runHistoryBack")}
          className="flex size-9 flex-none cursor-pointer items-center justify-center rounded-md text-ink transition-colors hover:bg-surface-muted focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
        >
          <ArrowLeft size="1.25rem" />
        </button>
        <h1 className="min-w-0 truncate text-2xl font-semibold">
          {t("runHistoryTitle")}
        </h1>
      </header>

      <div className="space-y-1 rounded-md border border-line bg-raised p-card">
        <p className="text-sm text-ink-muted">{t("runHistoryStartedAt")}</p>
        <p className="font-medium">
          {formatDateTime(entry.startedAtUnixMs, language)}
        </p>
        {terminal && events.length > 1 ? (
          <>
            <p className="pt-1 text-sm text-ink-muted">
              {t("runHistoryDuration")}
            </p>
            <p className="text-sm">{formatDuration(runDurationMs(events))}</p>
          </>
        ) : null}
        {tasks.length > 0 ? (
          <>
            <p className="pt-1 text-sm text-ink-muted">
              {t("runHistoryTasks")}
            </p>
            <p className="text-sm">
              {tasks.join(language === "zh" ? "、" : ", ")}
            </p>
          </>
        ) : null}
      </div>

      <ol className="space-y-1 rounded-lg border border-line bg-raised p-card-dense">
        {events.map((event) => {
          const key = `${event.executionId}-${event.sequence}`;
          const category = runEventCategory(event);
          const expanded = expandedKey === key;
          const message = localizeRunEvent(event, language);
          return (
            <li key={key} className="text-sm">
              <div className="flex items-start gap-2">
                <time className="w-12 flex-none text-xs text-ink-muted">
                  {new Date(event.atUnixMs).toLocaleTimeString([], {
                    hour12: false,
                  })}
                </time>
                <div className="flex w-14 flex-none flex-col items-start gap-1">
                  <span
                    className={`flex h-5 max-w-full items-center truncate rounded-sm border px-1.5 text-xs font-medium ${
                      category === "focus"
                        ? "border-accent/40 bg-accent/10 text-accent"
                        : "border-line bg-surface-muted text-ink-muted"
                    }`}
                  >
                    {t(CATEGORY_KEYS[category])}
                  </span>
                </div>
                {category === "focus" ? (
                  <div className="flex min-w-0 flex-1 items-start gap-1">
                    <RichDescription
                      text={message}
                      className="min-w-0 flex-1 break-words"
                    />
                    {event.data != null && (
                      <button
                        type="button"
                        aria-expanded={expanded}
                        aria-label={t("runHistoryEventDetails")}
                        title={t("runHistoryEventDetails")}
                        onClick={() =>
                          setExpandedKey(expanded ? undefined : key)
                        }
                        className="flex size-6 flex-none cursor-pointer items-center justify-center rounded-md text-ink-muted transition-colors hover:bg-surface-muted focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
                      >
                        <ChevronDown
                          size="1rem"
                          className={expanded ? "rotate-180" : undefined}
                        />
                      </button>
                    )}
                  </div>
                ) : event.data != null ? (
                  <button
                    type="button"
                    aria-expanded={expanded}
                    onClick={() => setExpandedKey(expanded ? undefined : key)}
                    className="min-w-0 flex-1 cursor-pointer break-words text-left underline decoration-line underline-offset-2 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
                  >
                    {message}
                  </button>
                ) : (
                  <p className="min-w-0 flex-1 break-words">{message}</p>
                )}
              </div>
              {expanded ? (
                <EventDetails
                  data={event.data}
                  title={t("runHistoryPipelineTransitions")}
                />
              ) : null}
            </li>
          );
        })}
      </ol>

      <div className="flex items-center justify-between gap-2 rounded-md border border-line bg-raised p-card">
        <p className="min-w-0 text-sm text-ink-muted">
          {terminal
            ? `${t("runHistoryEndedAt")}: ${formatDateTime(terminal.atUnixMs, language)}`
            : null}
        </p>
        <span
          className={`flex h-6 flex-none items-center rounded-sm border px-2 text-xs font-medium ${OUTCOME_TONES[outcome]}`}
        >
          {t(OUTCOME_KEYS[outcome])}
        </span>
      </div>
    </div>
  );
}

function EventDetails({
  data,
  title,
}: {
  data?: Record<string, unknown>;
  title: string;
}): ReactElement {
  const transitions = extractPipelineTransitions(data);
  const seen = new Map<string, number>();
  return (
    <div className="mt-1 space-y-1.5">
      {transitions.length > 0 ? (
        <div className="rounded-md border border-line bg-surface-muted p-2 text-xs">
          <p className="mb-1 font-medium text-ink">{title}</p>
          <ol className="space-y-0.5 text-ink-muted">
            {transitions.map((step) => {
              const baseKey = `${step.taskId}:${step.from}->${step.to}:${step.reason}`;
              const count = (seen.get(baseKey) ?? 0) + 1;
              seen.set(baseKey, count);
              return (
                <li
                  key={`${baseKey}#${count}`}
                  className="flex flex-wrap items-baseline gap-x-1.5 break-all"
                >
                  <span className="text-ink">
                    {step.from} → {step.to}
                  </span>
                  <span>({step.reason})</span>
                  {step.parentTaskId != null && step.parentTaskId !== 0 ? (
                    <span>
                      #{step.parentTaskId}→#{step.taskId}
                    </span>
                  ) : null}
                </li>
              );
            })}
          </ol>
        </div>
      ) : null}
      <pre className="max-h-48 overflow-auto rounded-md border border-line bg-surface-muted p-2 text-xs text-ink-muted">
        {JSON.stringify(data, null, 2)}
      </pre>
    </div>
  );
}

export function MissingRecord({ onBack }: { onBack: () => void }) {
  const { t } = useTranslation();
  return (
    <div className="space-y-card-gap">
      <header className="flex items-center gap-2">
        <button
          type="button"
          onClick={onBack}
          aria-label={t("runHistoryBack")}
          className="flex size-9 flex-none cursor-pointer items-center justify-center rounded-md text-ink transition-colors hover:bg-surface-muted focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
        >
          <ArrowLeft size="1.25rem" />
        </button>
        <h1 className="min-w-0 truncate text-2xl font-semibold">
          {t("runHistoryTitle")}
        </h1>
      </header>
      <p className="rounded-md border border-line bg-raised p-card text-sm text-ink-muted">
        {t("runHistoryMissing")}
      </p>
    </div>
  );
}
