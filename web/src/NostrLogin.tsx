import { KeyRound, LogIn } from "lucide-react";
import { useState, type ReactNode } from "react";

import { LoginScreen } from "@/components/LoginScreen";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";
import type { NostrLoginState } from "./useNostrLogin";

const METHOD: Record<NonNullable<NostrLoginState["method"]>, string> = {
  extension: "extension",
  signer: "remote signer",
  nsec: "your key",
};

/**
 * Armada's Log in button, opening its login screen; once logged in, who is.
 * `description` tells the screen which key this needs.
 */
export function NostrLogin({ login, description, className }: { login: NostrLoginState; description?: ReactNode; className?: string }) {
  const [open, setOpen] = useState(false);

  if (login.pk) {
    return (
      <div className={cn("flex items-center gap-3 clip-corner-lg bg-secondary/50 p-3", className)}>
        {login.profile.picture ? (
          <img className="size-10 shrink-0 rounded-full object-cover" src={login.profile.picture} alt="" referrerPolicy="no-referrer" />
        ) : (
          <span className="grid size-10 shrink-0 place-items-center clip-corner bg-primary/15 text-primary">
            <KeyRound className="size-5" />
          </span>
        )}
        <div className="min-w-0 flex-1">
          <div className="truncate text-sm font-medium">
            {login.profile.name ?? "Logged in"}
            {login.method && <span className="font-normal text-muted-foreground"> · {METHOD[login.method]}</span>}
          </div>
          <div className="truncate font-mono text-xs text-muted-foreground">{login.npub}</div>
        </div>
        <Button variant="ghost" size="sm" className="shrink-0 text-muted-foreground" onClick={login.disconnect}>
          Log out
        </Button>
      </div>
    );
  }

  return (
    <>
      <Button className={cn("w-full", className)} onClick={() => setOpen(true)}>
        <LogIn /> Log in
      </Button>
      <LoginScreen open={open} onClose={() => setOpen(false)} login={login} description={description} />
    </>
  );
}
