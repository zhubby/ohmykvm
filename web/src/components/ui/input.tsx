import { forwardRef } from 'react'
import type { InputHTMLAttributes } from 'react'
import { cn } from '../../lib/utils'

const Input = forwardRef<HTMLInputElement, InputHTMLAttributes<HTMLInputElement>>(({ className, ...props }, ref) => (
  <input ref={ref} className={cn('ui-input flex min-h-10 min-w-0 w-full rounded-md border border-[#526c7a] bg-[#080f14] px-3 py-2 text-sm text-[#f5f9fb] outline-none transition-colors placeholder:text-[#8299a6] hover:border-[#8ba6b4] focus-visible:border-[#57f3e7] focus-visible:ring-2 focus-visible:ring-[#57f3e7]/20 disabled:cursor-not-allowed disabled:opacity-40', className)} {...props} />
))
Input.displayName = 'Input'
export { Input }
