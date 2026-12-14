// Supabase Edge Function: gdrive-proxy
// Securely bridges authenticated Drive Vault users to your Google Drive storage
// using OAuth Refresh Token stored ONLY in Supabase Edge Function Secrets.
//
// Required Secrets (Supabase Dashboard -> Edge Functions -> Secrets):
//   GDRIVE_CLIENT_ID
//   GDRIVE_CLIENT_SECRET
//   GDRIVE_REFRESH_TOKEN
//   GDRIVE_ROOT_FOLDER_ID
//
// Built-in Supabase env vars used automatically:
//   SUPABASE_URL
//   SUPABASE_ANON_KEY

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Headers": "authorization, x-client-info, apikey, content-type",
  "Access-Control-Allow-Methods": "POST, OPTIONS",
};

function jsonResp(status: number, body: Record<string, unknown>): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { ...CORS_HEADERS, "Content-Type": "application/json; charset=utf-8" },
  });
}

async function verifySupabaseUser(authHeader: string | null): Promise<boolean> {
  if (!authHeader || !authHeader.startsWith("Bearer ")) return false;
  const supabaseUrl = Deno.env.get("SUPABASE_URL") ?? "";
  const anonKey = Deno.env.get("SUPABASE_ANON_KEY") ?? "";
  if (!supabaseUrl || !anonKey) return false;

  const resp = await fetch(`${supabaseUrl}/auth/v1/user`, {
    headers: {
      apikey: anonKey,
      Authorization: authHeader,
    },
  });
  return resp.ok;
}

async function getGoogleAccessToken(): Promise<string> {
  const clientId = Deno.env.get("GDRIVE_CLIENT_ID") ?? "";
  const clientSecret = Deno.env.get("GDRIVE_CLIENT_SECRET") ?? "";
  const refreshToken = Deno.env.get("GDRIVE_REFRESH_TOKEN") ?? "";

  if (!clientId || !clientSecret || !refreshToken) {
    throw new Error(
      "Missing Google Drive secrets (GDRIVE_CLIENT_ID, GDRIVE_CLIENT_SECRET, GDRIVE_REFRESH_TOKEN).",
    );
  }

  const body = new URLSearchParams({
    client_id: clientId,
    client_secret: clientSecret,
    refresh_token: refreshToken,
    grant_type: "refresh_token",
  });

  const resp = await fetch("https://oauth2.googleapis.com/token", {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body,
  });

  const data = await resp.json().catch(() => ({}));
  if (!resp.ok || !data.access_token) {
    throw new Error(
      `Google OAuth token refresh failed (${resp.status}): ${data.error_description || data.error || "unknown error"}`,
    );
  }
  return data.access_token as string;
}

Deno.serve(async (req: Request) => {
  if (req.method === "OPTIONS") {
    return new Response("ok", { headers: CORS_HEADERS });
  }

  if (req.method !== "POST") {
    return jsonResp(405, { error: "Method not allowed. Use POST." });
  }

  try {
    // 1. Verify the caller is a signed-in Drive Vault user
    const isAuthed = await verifySupabaseUser(req.headers.get("Authorization"));
    if (!isAuthed) {
      return jsonResp(401, { error: "Unauthorized. Please sign in to Drive Vault." });
    }

    const payload = await req.json().catch(() => null);
    if (!payload || typeof payload.action !== "string") {
      return jsonResp(400, { error: "Missing 'action' in JSON body." });
    }

    const accessToken = await getGoogleAccessToken();
    const rootFolderId = Deno.env.get("GDRIVE_ROOT_FOLDER_ID") ?? "";

    // 2. Action: start a Google Drive resumable upload session
    if (payload.action === "create-upload-url") {
      const fileName = String(payload.file_name || "file");
      const contentType = String(payload.content_type || "application/octet-stream");
      const metadata: Record<string, unknown> = { name: fileName };
      if (rootFolderId) {
        metadata.parents = [rootFolderId];
      }

      const initResp = await fetch(
        "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&fields=id",
        {
          method: "POST",
          headers: {
            Authorization: `Bearer ${accessToken}`,
            "Content-Type": "application/json; charset=UTF-8",
            "X-Upload-Content-Type": contentType,
          },
          body: JSON.stringify(metadata),
        },
      );

      if (!initResp.ok) {
        const errText = await initResp.text();
        return jsonResp(502, {
          error: `Google Drive upload init failed (${initResp.status}): ${errText}`,
        });
      }

      const uploadUrl = initResp.headers.get("Location");
      if (!uploadUrl) {
        return jsonResp(502, { error: "Google Drive did not return a resumable upload URL." });
      }
      return jsonResp(200, { upload_url: uploadUrl });
    }

    // 3. Action: download file bytes by Google Drive file ID
    if (payload.action === "download") {
      const fileId = String(payload.file_id || "").trim();
      if (!fileId) {
        return jsonResp(400, { error: "Missing 'file_id'." });
      }

      const dlResp = await fetch(
        `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(fileId)}?alt=media`,
        {
          headers: { Authorization: `Bearer ${accessToken}` },
        },
      );

      if (!dlResp.ok) {
        const errText = await dlResp.text();
        return jsonResp(dlResp.status, {
          error: `Google Drive download failed (${dlResp.status}): ${errText}`,
        });
      }

      return new Response(dlResp.body, {
        status: 200,
        headers: {
          ...CORS_HEADERS,
          "Content-Type": dlResp.headers.get("Content-Type") || "application/octet-stream",
        },
      });
    }

    // 4. Action: delete one or more Google Drive files
    if (payload.action === "delete") {
      const ids: string[] = Array.isArray(payload.file_ids)
        ? payload.file_ids.map((x: unknown) => String(x)).filter(Boolean)
        : [];
      let deleted = 0;
      for (const fileId of ids) {
        const delResp = await fetch(
          `https://www.googleapis.com/drive/v3/files/${encodeURIComponent(fileId)}`,
          {
            method: "DELETE",
            headers: { Authorization: `Bearer ${accessToken}` },
          },
        );
        if (delResp.ok || delResp.status === 404) {
          deleted += 1;
        }
      }
      return jsonResp(200, { deleted });
    }

    // 5. Action: read live Google Drive storage quota (Used / Limit)
    if (payload.action === "quota") {
      const aboutResp = await fetch(
        "https://www.googleapis.com/drive/v3/about?fields=storageQuota",
        {
          headers: { Authorization: `Bearer ${accessToken}` },
        },
      );
      const aboutData = await aboutResp.json().catch(() => ({}));
      if (!aboutResp.ok) {
        return jsonResp(502, {
          error: `Google Drive quota check failed (${aboutResp.status}): ${JSON.stringify(aboutData)}`,
        });
      }
      const q = aboutData.storageQuota || {};
      const usedBytes = Number(q.usage || 0);
      const limitBytes = Number(q.limit || 15 * 1024 * 1024 * 1024);
      return jsonResp(200, {
        used_bytes: usedBytes,
        limit_bytes: limitBytes,
      });
    }

    return jsonResp(400, { error: `Unknown action: ${payload.action}` });
  } catch (err) {
    return jsonResp(500, { error: err instanceof Error ? err.message : String(err) });
  }
});
