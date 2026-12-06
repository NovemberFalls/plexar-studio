import type { Mock } from "vitest";
import type { SettingsPageProps } from "../../components/settings/SettingsNav";

/**
 * The Settings shell hands every page `get/setField/isDirty`. Tests build a
 * minimal stand-in (some omit `isDirty`, since the page under test never reads
 * it) and keep `setField` as a spy so they can assert on its calls.
 */
export type TestSettingsProps = SettingsPageProps & { setField: Mock };
