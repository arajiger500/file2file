import { describe, expect, it } from "vitest";
import { handleUniversalEngine } from "./universal-engine";
import { ConversionRequest, ConversionResult, FormatOption } from "../types";

const start = (name: string, content: string, target: string) =>
    handleUniversalEngine<ConversionResult>("start_conversion", {
        request: {
            input_path: name,
            target_format: target,
            hardware_accel: false,
            strip_metadata: true,
            rawFile: new File([content], name),
        } satisfies ConversionRequest,
    });

const converted = async (name: string, content: string, target: string) => {
    const result = await start(name, content, target);
    expect(result.error).toBeUndefined();
    return (await fetch(result.download_url!)).text();
};

describe("browser engine", () => {
    it("writes CSV with the original columns and unaltered numbers", async () => {
        const json = JSON.stringify([{ z: -5, a: "=1+1", phone: "+90555" }, { z: 1.5, a: "x,y", extra: true }]);
        expect(await converted("data.json", json, "csv")).toBe(
            "z,a,phone,extra\n-5,'=1+1,+90555,\n1.5,\"x,y\",,true",
        );
    });

    it("reads quoted and semicolon-separated CSV", async () => {
        const read = async (csv: string) => JSON.parse(await converted("data.csv", csv, "json"));
        expect(await read('a,b\r\n"x ""y"", z",1\r\n')).toEqual([{ a: 'x "y", z', b: "1" }]);
        expect(await read("şehir;fiyat\nİzmir;1,5\n")).toEqual([{ "şehir": "İzmir", fiyat: "1,5" }]);
    });

    it("names the output after the input", async () => {
        const result = await start("my.report.csv", "a\n1\n", "json");
        expect(result.output_path).toBe("my.report_converted.json");
    });

    it("returns complete results for failures", async () => {
        for (const result of [
            await start("data.json", "{broken", "csv"),
            await start("movie.mp4", "", "mp3"),
            await start("notes.txt", "Çağrı ışık", "pdf"),
        ]) {
            expect(result).toMatchObject({ success: false, output_path: "", converted_size_bytes: 0 });
            expect(result.job_id).toBeTruthy();
            expect(result.input_path).toBeTruthy();
            expect(result.error).not.toMatch(/^Error:/);
        }
    });

    it("escapes text that becomes HTML", async () => {
        const html = await converted("a<b.txt", "one <script>\ntwo\n\nthree", "html");
        expect(html).toContain("<p>one &#60;script&#62;<br>two</p>\n<p>three</p>");
        expect(html).toContain("<title>a&#60;b</title>");
    });

    it("offers exactly the conversions it accepts", async () => {
        for (const extension of ["pdf", "md", "html", "jpeg", "csv", "docx", "psd", "heic", "tiff", ""]) {
            const formats = await handleUniversalEngine<FormatOption[]>("get_compatible_targets", { inputExt: extension });
            for (const format of formats) {
                const check = await handleUniversalEngine<{ is_valid: boolean }>("validate_job", {
                    inputPath: `file.${extension}`, targetFormat: format.extension,
                });
                expect(check.is_valid).toBe(true);
            }
            const undecodable = ["docx", "psd", "heic", "tiff", ""].includes(extension);
            expect(formats.length > 0).toBe(!undecodable);
        }
    });
});
