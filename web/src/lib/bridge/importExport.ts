// Import (cURL / Postman / OpenAPI) and export (request code / collection docs / model validation).
// Import/export logic lives in orbit-config::exchange (Rust); this file only bridges channels.
import { apiPost, isTauri, tauriInvoke } from "./client";
import type { HttpRequest, MockInterface } from "@/data/types";

// ─── Rich import types ─────────────────────────────
export interface ImportedEndpoint {
  name: string;
  method: string;
  url: string;
  headers: Record<string, string>;
  query_params: Record<string, string>;
  body: string;
  content_type: string;
  group: string;
  summary: string;
  model_ref: string;
  /** Auth type: none / bearer / basic / apikey / oauth2 */
  auth_type: string;
  /** Request parameter name for apiKey */
  auth_key_name: string;
  /** Where apiKey is injected: header / query */
  auth_add_to: string;
  /** Response examples (by status code) */
  responses: ImportedResponse[];
  /** Pre-request script (Postman event prerequest / OpenAPI x- extension) */
  pre_script?: string;
  /** Post-response script (Postman event test / OpenAPI x- extension) */
  post_script?: string;
  /** Complete lossless source definition (Orbit-exported OpenAPI/Postman documents) */
  definition?: Partial<HttpRequest> | null;
  /** Mock interface definitions carried by Orbit-exported documents */
  mocks?: Partial<MockInterface>[];
}

export interface ImportedResponse {
  status: number;
  name: string;
  body: string;
  /** Raw schema (including field descriptions; the frontend renders example field comments) */
  schema?: any;
}

export interface ImportedSchema {
  name: string;
  schema_json: any;
}

export interface ImportedEnvironment {
  name: string;
  variables?: Record<string, string>;
  secrets?: Record<string, string>;
}

export interface ImportParseResult {
  endpoints: ImportedEndpoint[];
  schemas: ImportedSchema[];
  /** Collection-level variables found in the document */
  variables?: Record<string, string>;
  /** Workspace global variables included by Orbit's export extension */
  global_variables?: Record<string, string>;
  /** Workspace environments included by Orbit's export extension */
  environments?: ImportedEnvironment[];
}

export async function parseImport(
  format: string,
  input: string,
): Promise<ImportParseResult> {
  if (isTauri()) {
    return tauriInvoke<ImportParseResult>("parse_import", { format, input });
  }
  return apiPost<ImportParseResult>("/api/import/parse", { format, input });
}

/** Import as an automation scenario (returns the full YAML) */
export async function importScenario(
  format: string,
  input: string,
): Promise<{ yaml: string }> {
  return apiPost<{ yaml: string }>("/api/import/scenario", { format, input });
}

// ─── Collection-level export (openapi / swagger / postman) ──────
// The backend data layer (Tauri DataService / Web server DataService) is the authoritative store;
// the frontend only passes the "export range", and the backend queries its own data to build the document (no snapshot upload anymore).

/**
 * Collection-level export; passing workspaceId (with an empty collectionId) exports every collection of that workspace.
 * @param format  document format (openapi / swagger / postman)
 * @param title   document title (request name / folder name / collection name / workspace name)
 * @param collectionId collection id (pass an empty string for a workspace-level export)
 * @param itemId  node id (omitted = the whole collection; folder = a folder; request = a single request)
 * @param workspaceId target workspace (for workspace-level exports)
 */
export async function exportCollection(
  format: string,
  title: string,
  collectionId: string,
  itemId?: string,
  workspaceId?: string,
): Promise<string> {
  if (isTauri()) {
    return tauriInvoke<string>("export_collection", {
      request: {
        format,
        title,
        collectionId,
        itemId,
        workspaceId: workspaceId ?? null,
      },
    });
  }
  const res = await apiPost<{ content: string }>("/api/export/collection", {
    format,
    title,
    collectionId,
    itemId,
    workspaceId: workspaceId ?? null,
  });
  return res.content;
}

// ─── Export preview / diagnostics ─────────────────────────────

export interface ExportPreviewIssue {
  severity: "error" | "warning" | string;
  /** Machine-readable code, localized by the UI */
  code: string;
  /** Extra context (path, method, protocol, ...) */
  detail?: string;
}

export interface ExportPreviewEndpoint {
  name: string;
  method: string;
  url: string;
  protocol: string;
  group: string;
  /** Whether the endpoint is included in the exported document */
  included: boolean;
  issues: ExportPreviewIssue[];
}

export interface ExportPreviewResult {
  format: string;
  title: string;
  endpoints: ExportPreviewEndpoint[];
  total: number;
  exportable: number;
  errorCount: number;
  warningCount: number;
}

/** Check an export range before exporting: flags endpoints that would be dropped or malformed. */
export async function previewExport(
  format: string,
  title: string,
  collectionId: string,
  itemId?: string,
  workspaceId?: string,
): Promise<ExportPreviewResult> {
  if (isTauri()) {
    return tauriInvoke<ExportPreviewResult>("preview_export_collection", {
      request: {
        format,
        title,
        collectionId,
        itemId,
        workspaceId: workspaceId ?? null,
      },
    });
  }
  return apiPost<ExportPreviewResult>("/api/export/preview", {
    format,
    title,
    collectionId,
    itemId,
    workspaceId: workspaceId ?? null,
  });
}

export async function readTextFile(path: string): Promise<string> {
  if (isTauri()) {
    return tauriInvoke<string>("read_text_file", { path });
  }
  throw new Error("readTextFile only available in Tauri mode");
}

// ─── Export ──────────────────────────────────────────
export type ExportFormat =
  "curl" | "powershell" | "httpie" | "wget" | "fetch" | "python";

export async function exportRequest(
  request: {
    method: string;
    url: string;
    headers: Record<string, string>;
    body: string;
  },
  format: ExportFormat,
): Promise<string> {
  if (isTauri()) {
    return tauriInvoke<string>("export_request", { request, format });
  }
  return apiPost<string>(`/api/export/${format}`, request);
}

// ─── Response validation (models)──────────────────────────────
export interface ValidationResult {
  valid: boolean;
  errors: { path: string; message: string }[];
}

export async function validateResponseAgainstModel(
  responseBody: string,
  modelFields: string,
): Promise<ValidationResult> {
  if (isTauri()) {
    return tauriInvoke<ValidationResult>("validate_response_against_model", {
      responseBody,
      modelFields,
    });
  }
  return apiPost<ValidationResult>("/api/validate/model", {
    responseBody,
    modelFields,
  });
}
