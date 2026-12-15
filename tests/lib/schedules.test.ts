import { describe, expect, it } from "vitest";
import {
  createScheduleRule,
  dateTimePartsToEpochMs,
  daysInMonth,
  epochMsToDateTimeParts,
  scheduleHealthIssueKey,
  scheduleHealthIssues,
  scheduleRuleErrors,
  scheduleTriggerResultKey,
} from "../../src/lib/schedules";
import type { ScheduleHealth, ScheduleRule } from "../../src/lib/types";

const HEALTHY: ScheduleHealth = {
  backend: "shizuku",
  backendAvailable: true,
  backendGranted: true,
  batteryWhitelisted: true,
  exactAlarmAllowed: true,
  notificationsAllowed: true,
  overlayAllowed: true,
};

describe("schedule rules", () => {
  it("rejects incomplete fixed-time rules", () => {
    const rule = createScheduleRule("");
    expect(rule.forceStart).toBe(false);
    expect(scheduleRuleErrors(rule)).toContain("nameRequired");
    expect(scheduleRuleErrors(rule)).toContain("runConfigurationRequired");
    expect(scheduleRuleErrors(rule)).toContain("timeRequired");
  });

  it("accepts fixed and interval rules with valid values", () => {
    const fixed: ScheduleRule = {
      ...createScheduleRule("run"),
      name: "Daily",
      trigger: { kind: "fixedTime", days: [1], times: ["07:30"] },
    };
    expect(scheduleRuleErrors(fixed)).toEqual([]);

    const interval: ScheduleRule = {
      ...createScheduleRule("run"),
      name: "Every day",
      trigger: {
        kind: "interval",
        startEpochMs: 1767225600000,
        intervalDays: 1,
        intervalHours: 0,
      },
    };
    expect(scheduleRuleErrors(interval)).toEqual([]);
  });

  it("rejects zero intervals", () => {
    const rule: ScheduleRule = {
      ...createScheduleRule("run"),
      name: "Every hour",
      trigger: {
        kind: "interval",
        startEpochMs: 1767225600000,
        intervalDays: 0,
        intervalHours: 0,
      },
    };
    expect(scheduleRuleErrors(rule)).toContain("intervalInvalid");
  });

  it("round-trips local date-time parts and derives message keys", () => {
    const epochMs = new Date(2026, 0, 2, 3, 4).getTime();
    expect(epochMsToDateTimeParts(epochMs)).toEqual({
      year: 2026,
      month: 1,
      day: 2,
      hour: 3,
      minute: 4,
    });
    expect(
      dateTimePartsToEpochMs({
        year: 2026,
        month: 1,
        day: 2,
        hour: 3,
        minute: 4,
      }),
    ).toBe(epochMs);
    expect(scheduleTriggerResultKey("rejectedActive")).toBe(
      "scheduleResultRejectedActive",
    );
  });

  it("derives month lengths including leap years", () => {
    expect(daysInMonth(2026, 1)).toBe(31);
    expect(daysInMonth(2026, 2)).toBe(28);
    expect(daysInMonth(2024, 2)).toBe(29);
    expect(daysInMonth(2026, 4)).toBe(30);
  });

  it("reports no health issues when everything passes", () => {
    expect(scheduleHealthIssues(HEALTHY)).toEqual([]);
  });

  // A backend that is not running cannot be authorized either, so it must
  // report "down" instead of sending the user to grant access.
  it("separates a backend that is down from one that is not granted", () => {
    expect(
      scheduleHealthIssues({
        ...HEALTHY,
        backendAvailable: false,
        backendGranted: false,
      }),
    ).toEqual(["backendDown"]);
    expect(scheduleHealthIssues({ ...HEALTHY, backendGranted: false })).toEqual(
      ["backendNotGranted"],
    );
  });

  it("reports missing Root access without asking the user to start Shizuku", () => {
    const health: ScheduleHealth = {
      ...HEALTHY,
      backend: "root",
      backendAvailable: false,
      backendGranted: false,
    };

    expect(scheduleHealthIssues(health)).toEqual(["rootNotGranted"]);
    expect(scheduleHealthIssues({ ...health, backendAvailable: true })).toEqual(
      ["rootNotGranted"],
    );
    expect(scheduleHealthIssueKey("rootNotGranted")).toBe(
      "scheduleHealthRootNotGranted",
    );
    expect(
      scheduleHealthIssues({
        ...health,
        backendAvailable: true,
        backendGranted: true,
      }),
    ).toEqual([]);
  });

  it("reports each failing environment check once, in order", () => {
    expect(
      scheduleHealthIssues({
        ...HEALTHY,
        batteryWhitelisted: false,
        exactAlarmAllowed: false,
        notificationsAllowed: false,
        overlayAllowed: false,
      }),
    ).toEqual(["battery", "exactAlarm", "notification", "overlay"]);
  });
});
