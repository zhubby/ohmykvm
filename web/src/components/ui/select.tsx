import { forwardRef } from 'react'
import type { SelectHTMLAttributes } from 'react'
import { cn } from '../../lib/utils'

const Select = forwardRef<HTMLSelectElement, SelectHTMLAttributes<HTMLSelectElement>>(({ className, ...props }, ref) => (
  <select ref={ref} className={cn('flex min-h-10 w-full rounded-md border border-slate-700 bg-slate-950/80 px-3 py-2 text-sm text-slate-100 outline-none transition-colors focus-visible:border-amber-300/80 focus-visible:ring-2 focus-visible:ring-amber-300/20 disabled:cursor-not-allowed disabled:opacity-50', className)} {...props} />
))
Select.displayName = 'Select'
export { Select }
