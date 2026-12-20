import { forwardRef } from 'react'
import type { SelectHTMLAttributes } from 'react'
import { cn } from '../../lib/utils'

const Select = forwardRef<HTMLSelectElement, SelectHTMLAttributes<HTMLSelectElement>>(({ className, ...props }, ref) => (
  <select ref={ref} className={cn('ui-select flex min-h-10 min-w-0 w-full rounded-md border border-[#526c7a] bg-[#080f14] px-3 py-2 text-sm text-[#f5f9fb] outline-none transition-colors hover:border-[#8ba6b4] focus-visible:border-[#57f3e7] focus-visible:ring-2 focus-visible:ring-[#57f3e7]/20 disabled:cursor-not-allowed disabled:opacity-40', className)} {...props} />
))
Select.displayName = 'Select'
export { Select }
