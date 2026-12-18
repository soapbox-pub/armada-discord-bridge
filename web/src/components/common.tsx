import { Check, ChevronRight, Copy, type LucideIcon } from "lucide-react";
import { useState, type ComponentType, type ReactNode } from "react";
import { Link } from "react-router-dom";

import type { BridgeStatus } from "@/api";
import { cn } from "@/lib/utils";

const STATUS: Record<string, { label: string; dot: string; text: string }> = {
  active: { label: "live", dot: "bg-accent2 shadow-[0_0_8px_hsl(var(--accent2)/0.8)]", text: "text-accent2" },
  pending_confirm: { label: "awaiting confirm", dot: "bg-primary animate-pulse", text: "text-primary" },
  paused: { label: "paused", dot: "bg-muted-foreground", text: "text-muted-foreground" },
  severed: { label: "severed", dot: "bg-destructive", text: "text-destructive" },
  draft: { label: "draft", dot: "bg-muted-foreground/50", text: "text-muted-foreground" },
};

/**
 * A bridge's state as an LED. Cyan is the wake: a live bridge is the one
 * place it burns. An active bridge the manager isn't running right now gets a
 * hollow LED rather than a lie.
 */
export function StatusPill({ status, live, className }: { status: BridgeStatus; live?: boolean; className?: string }) {
  const s = STATUS[status] ?? { label: status.replace(/_/g, " "), dot: "bg-muted-foreground", text: "text-muted-foreground" };
  const idle = status === "active" && live === false;
  return (
    <span
      className={cn("inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap font-mono text-xs lowercase", s.text, className)}
      title={idle ? "Active, but not connected right now" : undefined}
    >
      <span className={cn("size-1.5 rounded-full", idle ? "border border-accent2 bg-transparent shadow-none" : s.dot)} />
      {idle ? "connecting" : s.label}
    </span>
  );
}

export function CopyButton({ value, label = "Copy", className }: { value: string; label?: string; className?: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      className={cn(
        "inline-grid size-8 shrink-0 place-items-center clip-corner text-muted-foreground transition-colors hover:bg-accent hover:text-foreground touch:size-11",
        className,
      )}
      onClick={() => {
        void navigator.clipboard.writeText(value).then(() => {
          setCopied(true);
          setTimeout(() => setCopied(false), 1400);
        });
      }}
    >
      {copied ? <Check className="size-3.5 text-accent2" /> : <Copy className="size-3.5" />}
    </button>
  );
}

export function GuildIcon({ name, icon, className }: { name: string; icon?: string; className?: string }) {
  if (icon) return <img src={icon} alt="" referrerPolicy="no-referrer" className={cn("size-9 shrink-0 rounded-full object-cover", className)} />;
  return (
    <span className={cn("grid size-9 shrink-0 place-items-center rounded-full bg-muted font-mono text-xs lowercase", className)}>
      {name.slice(0, 2)}
    </span>
  );
}

/** An Armada community, by its initials: cut-square, as armada's rail draws one. */
export function CommunityTile({ name, className }: { name: string; className?: string }) {
  return (
    <span className={cn("grid size-10 shrink-0 place-items-center clip-corner-lg bg-secondary text-xs font-semibold uppercase text-muted-foreground", className)}>
      {name.slice(0, 2)}
    </span>
  );
}

/** Armada's small uppercase section label. */
export function SectionLabel({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <span className={cn("text-2xs font-semibold uppercase tracking-wider text-muted-foreground", className)}>{children}</span>
  );
}

/*
 * Armada's settings primitives (armada/src/components/settings/SettingsSection.tsx):
 * a page is a stack of groups, each a small uppercase heading over one
 * cut-corner card of rows parted by 2px gaps of the page behind it.
 */

/** One card for a list of rows, parted by gaps rather than drawn lines. */
export const LIST_CARD = "divided overflow-hidden bg-chrome clip-panel";

export type Tone = "primary" | "accent2" | "success" | "warning" | "destructive" | "muted" | "discord";

const TONE_CLASS: Record<Tone, string> = {
  primary: "bg-primary/15 text-primary",
  accent2: "bg-accent2/15 text-accent2",
  success: "bg-success/15 text-success",
  warning: "bg-warning/15 text-warning",
  destructive: "bg-destructive/15 text-destructive",
  muted: "bg-muted-foreground/15 text-muted-foreground",
  discord: "bg-discord/15 text-discord",
};

/** A row's leading icon: an identity tile, not a control, so rounded without the cut. */
export function IconTile({ icon: Icon, tone = "muted", className }: { icon: LucideIcon | ComponentType<{ className?: string }>; tone?: Tone; className?: string }) {
  return (
    <span className={cn("flex size-8 shrink-0 items-center justify-center rounded-[0.55rem]", TONE_CLASS[tone], className)}>
      <Icon className="size-5" />
    </span>
  );
}

/** A group: heading (with an optional action at its end), one card of rows, a footnote. */
export function ListGroup({
  title,
  action,
  footer,
  className,
  cardClassName,
  children,
}: {
  title?: ReactNode;
  action?: ReactNode;
  footer?: ReactNode;
  className?: string;
  cardClassName?: string;
  children: ReactNode;
}) {
  return (
    <section className={cn("space-y-1.5", className)}>
      {title && (
        <div className={cn("flex min-h-8 items-center gap-1 pl-4", action ? "pr-2" : "pr-4")}>
          <h2 className="min-w-0 flex-1 text-2xs font-semibold uppercase tracking-wider text-muted-foreground">{title}</h2>
          {action}
        </div>
      )}
      <div className={cn(LIST_CARD, cardClassName)}>{children}</div>
      {footer && <div className="px-4 text-xs leading-snug text-muted-foreground">{footer}</div>}
    </section>
  );
}

const ROW = "flex w-full items-center gap-3 px-4 py-3 text-left min-h-[3.25rem] touch:min-h-14";
const PRESSABLE = "gutter-tick transition-colors hover:bg-accent/40 active:bg-accent/60 focus-visible:outline-none focus-visible:bg-accent/40";

/** One row: icon tile, label over a short description, a value or control, and a chevron when it opens something. */
export function ListRow({
  icon,
  tone,
  label,
  description,
  value,
  children,
  to,
  href,
  onClick,
  disabled,
  chevron,
  destructive,
  title,
  className,
}: {
  icon?: LucideIcon | ComponentType<{ className?: string }>;
  tone?: Tone;
  label: ReactNode;
  description?: ReactNode;
  /** Muted text at the end: the current value. */
  value?: ReactNode;
  children?: ReactNode;
  to?: string;
  href?: string;
  onClick?: () => void;
  disabled?: boolean;
  chevron?: boolean;
  destructive?: boolean;
  title?: string;
  className?: string;
}) {
  const pressable = Boolean(to || href || onClick);
  const body = (
    <>
      {icon && <IconTile icon={icon} tone={tone} />}
      <span className="min-w-0 flex-1 space-y-0.5">
        <span className={cn("block text-sm font-medium leading-tight", destructive && "text-destructive")}>{label}</span>
        {description && <span className="block text-xs leading-snug text-muted-foreground">{description}</span>}
      </span>
      {value !== undefined && <span className="min-w-0 max-w-[50%] shrink-0 truncate text-right text-sm text-muted-foreground">{value}</span>}
      {children}
      {(chevron ?? Boolean(to)) && <ChevronRight className="size-4 shrink-0 text-muted-foreground/70" aria-hidden />}
    </>
  );
  const cls = cn(ROW, pressable && PRESSABLE, disabled && "pointer-events-none opacity-50", className);
  if (to) return <Link to={to} className={cls} title={title}>{body}</Link>;
  if (href) return <a href={href} target="_blank" rel="noreferrer" className={cls} title={title}>{body}</a>;
  if (onClick) return <button type="button" onClick={onClick} disabled={disabled} className={cls} title={title}>{body}</button>;
  return <div className={cls} title={title}>{body}</div>;
}

/** `#name`, with the hash dimmed the way both clients draw it. */
export function ChannelName({ name, className }: { name?: string; className?: string }) {
  return (
    <span className={cn("min-w-0 truncate", className)}>
      <span className="mr-0.5 text-muted-foreground/70">#</span>
      {name ?? "unknown"}
    </span>
  );
}
