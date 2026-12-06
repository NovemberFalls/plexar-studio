// Temporary probe: compile a small snippet with the TypeScript API to answer
// strict-mode questions. Deleted after use.
const ts = require("typescript");

const snippets = {
  q1_record_any_to_indexed_iface: `
    type Dyn = Record<string, any>;
    interface TopBarUser { name?: string; picture?: string; [extra: string]: unknown }
    declare const user: Dyn | null;
    const u: TopBarUser | null = user;
  `,
  q2_record_unknown: `
    interface TopBarUser { name?: string; picture?: string; [extra: string]: unknown }
    declare const r2: Record<string, unknown>;
    const u2: TopBarUser = r2;
  `,
  q3_closure_narrowing_param: `
    declare const setFillWidth: ((v: boolean | ((prev: boolean) => boolean)) => void) | undefined;
    const toggle = !setFillWidth ? null : (() => setFillWidth((v) => !v));
  `,
  q4_aliased_guard_call: `
    declare const onLoadLocalModel: ((providerId?: string, modelId?: string) => void) | undefined;
    declare const m: { localProviderId?: string; localModelId?: string };
    const showLoad = m.localProviderId !== undefined && onLoadLocalModel;
    const cb = () => { if (showLoad) onLoadLocalModel(m.localProviderId, m.localModelId); };
  `,
  q5_array_isany_narrowing: `
    declare const data: any;
    const models = Array.isArray(data.models) ? data.models : [];
    const src = data.source ?? null;
  `,
};

const compilerOptions = { strict: true, target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext, moduleResolution: ts.ModuleResolutionKind.Bundler, noEmit: true };

for (const [name, code] of Object.entries(snippets)) {
  const fileName = "probe.ts";
  const host = {
    getScriptFileNames: () => [fileName],
    getScriptVersion: () => "1",
    getScriptSnapshot: (f) => (f === fileName ? ts.ScriptSnapshot.fromString(code) : undefined),
    getCurrentDirectory: () => "/",
    getCompilationSettings: () => compilerOptions,
    getDefaultLibFileName: (o) => ts.getDefaultLibFilePath(o),
    fileExists: ts.sys.fileExists,
    readFile: ts.sys.readFile,
    readDirectory: ts.sys.readDirectory,
  };
  const program = ts.createProgram([fileName], compilerOptions, host);
  const diagnostics = ts.getPreEmitDiagnostics(program);
  console.log(`=== ${name}: ${diagnostics.length === 0 ? "OK" : "ERRORS"}`);
  for (const d of diagnostics) {
    const msg = ts.flattenDiagnosticMessageText(d.messageText, " ");
    console.log(`  TS${d.code}: ${msg}`);
  }
}
console.log("TS version:", ts.version);
