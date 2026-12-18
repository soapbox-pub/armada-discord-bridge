import { Check, ChevronDown, Copy, ExternalLink, FileUp, Loader2, QrCode as QrCodeIcon } from "lucide-react";
import { useEffect, useRef, useState, type ChangeEvent, type FormEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";

import { Crest } from "@/components/brand/marks";
import { QrCode } from "@/components/QrCode";
import { WizardShell, WizardStepBody } from "@/components/WizardShell";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { toast } from "@/components/ui/toaster";
import { errText } from "@/lib/utils";
import type { ConnectSession, ConnectStatus, NostrLoginState } from "@/useNostrLogin";

const isMobileDevice = () => /Android|iPhone|iPad|iPod|Mobile/i.test(navigator.userAgent);

/**
 * The login screen, after armada's (armada/src/components/auth/LoginScreen.tsx):
 * an extension, a remote signer by QR or signer-app link, or a key or bunker://
 * link in the one field. Armada's "Log in with another device" has no portal
 * counterpart, so the remote signer takes its place.
 */
export function LoginScreen({
  open,
  onClose,
  login,
  description,
}: {
  open: boolean;
  onClose: () => void;
  login: NostrLoginState;
  description?: ReactNode;
}) {
  const [input, setInput] = useState("");
  const [error, setError] = useState("");
  const [extensionError, setExtensionError] = useState("");
  const [busy, setBusy] = useState(false);
  const [session, setSession] = useState<ConnectSession | null>(null);
  const [status, setStatus] = useState<ConnectStatus | null>(null);
  const [connectError, setConnectError] = useState("");
  const [showQr, setShowQr] = useState(false);
  // Mobile: progress shows once the signer app was opened, not while the link merely exists.
  const [openedApp, setOpenedApp] = useState(false);
  const [copied, setCopied] = useState(false);
  const [mobile] = useState(isMobileDevice);
  const file = useRef<HTMLInputElement>(null);

  // The listening effect runs per link, not per parent render.
  const loginRef = useRef(login);
  const onCloseRef = useRef(onClose);
  useEffect(() => {
    loginRef.current = login;
    onCloseRef.current = onClose;
  });

  useEffect(() => {
    if (open) return;
    setInput("");
    setError("");
    setExtensionError("");
    setBusy(false);
    setSession(null);
    setStatus(null);
    setConnectError("");
    setShowQr(false);
    setOpenedApp(false);
    setCopied(false);
  }, [open]);

  useEffect(() => {
    if (!session) return;
    const controller = new AbortController();
    loginRef.current
      .awaitConnect(session, controller.signal, (s) => {
        if (!controller.signal.aborted) setStatus(s);
      })
      .then(() => {
        if (!controller.signal.aborted) onCloseRef.current();
      })
      .catch((e: unknown) => {
        if (controller.signal.aborted) return;
        setStatus(null);
        setConnectError(errText(e));
      });
    return () => controller.abort();
  }, [session]);

  function startSession(): ConnectSession {
    const s = login.createConnectSession();
    setConnectError("");
    setStatus(null);
    setSession(s);
    return s;
  }

  function showQrView() {
    if (!session) startSession();
    setShowQr(true);
  }

  // Hands the pairing link to a signer app. On a desktop with no app for the
  // scheme nothing opens, so the QR and its link stay up as the fallback.
  function openSignerApp() {
    const s = session ?? startSession();
    setOpenedApp(true);
    if (!mobile) setShowQr(true);
    window.location.href = s.uri;
  }

  function cancelConnect() {
    setSession(null);
    setStatus(null);
    setConnectError("");
    setShowQr(false);
    setOpenedApp(false);
    setCopied(false);
  }

  async function copyLink() {
    if (!session) return;
    try {
      await navigator.clipboard.writeText(session.uri);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
      toast({ title: "Link copied", description: "Paste it into your signer app." });
    } catch {
      toast({ title: "Couldn't copy", description: "Select the link and copy it yourself.", variant: "destructive" });
    }
  }

  async function logInWithExtension() {
    setBusy(true);
    setExtensionError("");
    try {
      await login.loginExtension();
      onClose();
    } catch (e) {
      setExtensionError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  // An nsec logs in here; a bunker:// link connects the signer it names.
  async function submit(e: FormEvent) {
    e.preventDefault();
    const text = input.trim();
    if (!text) return;
    setBusy(true);
    setError("");
    try {
      if (/^bunker:\/\//i.test(text)) await login.loginBunker(text);
      else login.loginNsec(text);
      setInput("");
      onClose();
    } catch (err) {
      setError(errText(err));
    } finally {
      setBusy(false);
    }
  }

  function readKeyFile(e: ChangeEvent<HTMLInputElement>) {
    const picked = e.target.files?.[0];
    e.target.value = "";
    if (!picked) return;
    setError("");
    const reader = new FileReader();
    reader.onload = () => {
      try {
        login.loginNsec(String(reader.result ?? ""));
        onClose();
      } catch {
        setError("That file doesn't hold a secret key.");
      }
    };
    reader.onerror = () => setError("Couldn't read that file.");
    reader.readAsText(picked);
  }

  if (!open) return null;

  // Desktop keeps the QR up (still scannable) until the signer answers.
  const progress = status === "getting-public-key" || (mobile && openedApp && status !== null);
  const view = connectError ? "error" : progress ? "progress" : showQr ? "qr" : "form";

  return createPortal(
    <WizardShell index={0} total={0} stepKey={view} onClose={onClose}>
      <WizardStepBody glyph={<Crest className="size-14" />} title="log in" description={view === "form" ? description : null}>
        <div className="space-y-4 text-left">
          {view === "error" ? (
            <div className="flex flex-col items-center gap-3 py-4">
              <p className="text-center text-sm text-destructive">{connectError}</p>
              <Button variant="secondary" onClick={cancelConnect}>
                Try again
              </Button>
            </div>
          ) : view === "progress" ? (
            <div className="flex flex-col items-center gap-4 py-6">
              <Loader2 className="size-8 animate-spin text-primary" />
              <p className="text-center text-sm text-muted-foreground">
                {status === "getting-public-key" ? "Getting your public key…" : "Waiting for your signer…"}
              </p>
              <button type="button" onClick={cancelConnect} className="text-sm font-medium text-primary underline-offset-4 hover:underline">
                Cancel
              </button>
            </div>
          ) : view === "qr" ? (
            <div className="flex flex-col items-center gap-4">
              <QrCode value={session?.uri ?? ""} alt="Signer connect QR code" />
              <p className="text-center text-sm text-muted-foreground">
                Scan it with a signer app to log in, or copy the link if your signer is on this device.
              </p>
              {session && (
                <div className="relative w-full">
                  <Input
                    readOnly
                    value={session.uri}
                    aria-label="Signer connect link"
                    className="pr-12 font-mono text-xs"
                    onFocus={(e) => e.currentTarget.select()}
                  />
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="absolute right-0 top-0 h-full w-10 text-muted-foreground touch:w-11"
                    aria-label={copied ? "Link copied" : "Copy link"}
                    title={copied ? "Copied" : "Copy link"}
                    onClick={() => void copyLink()}
                  >
                    {copied ? <Check className="text-accent2" /> : <Copy />}
                  </Button>
                </div>
              )}
              {mobile && (
                <Button variant="secondary" className="w-full" onClick={openSignerApp}>
                  <ExternalLink /> Open signer app
                </Button>
              )}
              <p className="flex items-center gap-2 text-xs text-muted-foreground">
                <Loader2 className="size-3.5 animate-spin" /> Waiting for your signer…
              </p>
              <button type="button" onClick={cancelConnect} className="text-sm text-muted-foreground hover:text-foreground">
                Back
              </button>
            </div>
          ) : (
            <>
              {hasExtension() && (
                <div className="space-y-3">
                  {extensionError && (
                    <Alert variant="destructive">
                      <AlertDescription>{extensionError}</AlertDescription>
                    </Alert>
                  )}
                  <Button size="lg" className="w-full" disabled={busy} onClick={() => void logInWithExtension()}>
                    Log in with extension
                  </Button>
                  <Rule>or</Rule>
                </div>
              )}

              <div className="space-y-3">
                <Button variant="secondary" size="lg" className="w-full" disabled={busy} onClick={showQrView}>
                  <QrCodeIcon /> Connect a remote signer
                </Button>
                <Rule>or</Rule>
              </div>

              <form onSubmit={(e) => void submit(e)} className="space-y-3">
                <div className="relative">
                  <Input
                    type="password"
                    value={input}
                    onChange={(e) => {
                      setInput(e.target.value);
                      if (error) setError("");
                    }}
                    placeholder="nsec1… or bunker://…"
                    aria-label="Secret key or bunker link"
                    autoComplete="off"
                    spellCheck={false}
                    aria-invalid={error ? true : undefined}
                    className="pr-12"
                  />
                  <input ref={file} type="file" accept=".txt" className="hidden" onChange={readKeyFile} />
                  <DropdownMenu>
                    <DropdownMenuTrigger asChild>
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon"
                        className="absolute right-0 top-0 h-full w-10 text-muted-foreground touch:w-11"
                        aria-label="More login options"
                        title="More login options"
                      >
                        <ChevronDown />
                      </Button>
                    </DropdownMenuTrigger>
                    <DropdownMenuContent align="end">
                      <DropdownMenuItem onSelect={() => file.current?.click()}>
                        <FileUp /> Select key file
                      </DropdownMenuItem>
                      <DropdownMenuItem onSelect={openSignerApp}>
                        <ExternalLink /> Open signer app
                      </DropdownMenuItem>
                    </DropdownMenuContent>
                  </DropdownMenu>
                </div>
                {error && <p className="text-sm text-destructive">{error}</p>}
                <Button type="submit" size="lg" className="w-full" disabled={busy || !input.trim()}>
                  {busy ? (
                    <>
                      <Loader2 className="animate-spin" /> Logging in…
                    </>
                  ) : (
                    "Log in"
                  )}
                </Button>
              </form>

              <p className="text-center text-xs leading-relaxed text-muted-foreground">
                A pasted key stays in this tab: it's never sent to the portal or saved. New here?{" "}
                <a href="https://armada.buzz" target="_blank" rel="noreferrer" className="font-medium text-primary hover:underline">
                  Create an account in Armada
                </a>
                .
              </p>
            </>
          )}
        </div>
      </WizardStepBody>
    </WizardShell>,
    document.body,
  );
}

function hasExtension(): boolean {
  return typeof window !== "undefined" && Boolean(window.nostr);
}

function Rule({ children }: { children: ReactNode }) {
  return (
    <div className="flex items-center gap-3">
      <span className="h-px flex-1 bg-[hsl(var(--chrome-divider))]" />
      <span className="text-xs uppercase tracking-wider text-muted-foreground">{children}</span>
      <span className="h-px flex-1 bg-[hsl(var(--chrome-divider))]" />
    </div>
  );
}
