import type { HTMLAttributes } from 'react'
import { cn } from '../../lib/utils'

export function Badge({ className, ...props }: HTMLAttributes<HTMLSpanElement>) {
  return <span className={cn('ui-badge inline-flex items-center gap-1.5 rounded border px-2 py-1 font-mono text-[10px] font-medium leading-none tracking-wide', className)} {...props} />
}
