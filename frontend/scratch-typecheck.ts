// Temporary probe for TS behavior questions — deleted after use.
type Dyn = Record<string, any>;
interface TopBarUser { name?: string; picture?: string; [extra: string]: unknown }

declare const user: Dyn | null;
const u: TopBarUser | null = user; // Q1: is Record<string, any> assignable to TopBarUser?

declare const r2: Record<string, unknown>;
const u2: TopBarUser = r2; // Q2: Record<string, unknown> -> TopBarUser?

// Q3: closure narrowing of a never-reassigned parameter
declare const setFillWidth: ((v: boolean | ((prev: boolean) => boolean)) => void) | undefined;
const toggle = !setFillWidth ? null : (() => setFillWidth((v) => !v));

// Q4: optional callback invoked inside JSX-style callback after && guard
declare const onLoadLocalModel: ((providerId?: string, modelId?: string) => void) | undefined;
declare const m: { localProviderId?: string; localModelId?: string };
const showLoad = m.localProviderId !== undefined && onLoadLocalModel;
const cb = () => { if (showLoad) onLoadLocalModel(m.localProviderId, m.localModelId); };

export { u, u2, toggle, cb };
