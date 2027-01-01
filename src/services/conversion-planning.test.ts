import { describe, expect, it } from "vitest";
import { DEFAULT_SETTINGS, intersectFormatGroups, sanitizeSettings } from "./conversion-planning";
import { FormatOption } from "../types";

describe("sanitizeSettings", () => {
    it("keeps the best quality setting", () => {
        expect(sanitizeSettings({ crf: 0 }).crf).toBe(0);
        expect(sanitizeSettings({ crf: 51 }).crf).toBe(51);
    });

    it("replaces damaged values with safe ones", () => {
        expect(sanitizeSettings(null)).toEqual(DEFAULT_SETTINGS);
        expect(sanitizeSettings({
            crf: null, resolution: "../x", selectedEncoder: "rm", audioBitrate: "1k", collisionPolicy: "ask", maxParallelJobs: 99,
        })).toEqual(DEFAULT_SETTINGS);
        expect(sanitizeSettings({ crf: 900 }).crf).toBe(51);
    });
});

describe("intersectFormatGroups", () => {
    it("offers only formats that every file supports", () => {
        const group = (...extensions: string[]) => extensions.map(extension => ({ extension }) as FormatOption);
        const common = intersectFormatGroups([group("png", "pdf", "webp"), group("webp", "png")]);
        expect(common.map(format => format.extension)).toEqual(["png", "webp"]);
        expect(intersectFormatGroups([group("png"), []])).toEqual([]);
        expect(intersectFormatGroups([])).toEqual([]);
    });
});
