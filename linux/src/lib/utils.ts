import { clsx, type ClassValue } from "clsx"
import { twMerge } from "tailwind-merge"

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

/**
 * The text of an error.
 *
 * A Tauri command hands its error back as a string, but a rejected promise
 * may also carry an `Error`, an object with a `message`, or nothing at all.
 * Every shape is turned into a line of text, so a page can always show one.
 */
export function toMessage(error: unknown): string {
  if (typeof error === "string") return error.length > 0 ? error : "未知错误"
  if (error instanceof Error) return error.message.length > 0 ? error.message : "未知错误"
  if (error && typeof error === "object" && "message" in error) {
    const message = (error as { message?: unknown }).message
    if (typeof message === "string" && message.length > 0) return message
  }
  if (error === null || error === undefined) return "未知错误"
  return String(error)
}
