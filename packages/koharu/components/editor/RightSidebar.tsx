'use client'

import { BookA, BookOpenText, Bot, Layers3, ListChecks } from 'lucide-react'
import { useTranslation } from 'react-i18next'

import { AgentPanel } from '@/components/editor/AgentPanel'
import { GlossaryPanel } from '@/components/editor/GlossaryPanel'
import { LayersPanel } from '@/components/editor/LayersPanel'
import { ReviewPanel } from '@/components/editor/ReviewPanel'
import { StoryPanel } from '@/components/editor/StoryPanel'
import { openFind } from '@/lib/find'
import { useProject } from '@/lib/queries'
import { useKeyboard, useShortcut } from '@/lib/shortcuts'
import { useKoharuStore, type Panel } from '@/lib/store'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@koharu/ui/components/tabs'
import { Tooltip, TooltipContent, TooltipTrigger } from '@koharu/ui/components/tooltip'

const tabs = [
  ['layers', Layers3],
  ['story', BookOpenText],
  ['glossary', BookA],
  ['review', ListChecks],
  ['agent', Bot],
] as const satisfies ReadonlyArray<readonly [Panel, typeof Layers3]>

/** The right pane's tabs each take its full height, as Photoshop groups its
 * panels. The agent's tab stays mounted, so a switch leaves its transcript where it was. */
export function RightSidebar() {
  const { t } = useTranslation()
  const project = useProject().data?.id ?? null
  const panel = useKoharuStore((state) => state.panel)
  const showPanel = useKoharuStore((state) => state.showPanel)
  // Photoshop's key for Layers, which switches between Layers and Story.
  const next = panel === 'layers' ? 'story' : 'layers'
  useShortcut('layers', () => showPanel(next), { preventDefault: true, enableOnFormTags: true })
  useShortcut('find', openFind, { preventDefault: true, enableOnFormTags: true })
  const keyboard = useKeyboard()
  // The shown tab in the accent colour, hovered or not, its underline too.
  const tab =
    'h-7 flex-none gap-1 px-1.5 text-[10px] font-semibold after:bg-primary data-active:text-primary data-active:hover:text-primary [&_svg]:size-3'
  return (
    <aside className='flex h-full min-h-0 flex-col bg-[var(--surface-panel)]'>
      <Tabs
        value={panel}
        onValueChange={(next) => showPanel(next as Panel)}
        className='min-h-0 flex-1 gap-0'
      >
        <TabsList
          variant='line'
          className='h-10 w-full shrink-0 justify-start overflow-x-auto rounded-none border-b border-border/80 px-1'
        >
          {tabs.map(([value, Icon]) => (
            <Tooltip key={value} disabled={value !== next}>
              <TooltipTrigger render={<TabsTrigger value={value} className={tab} />}>
                <Icon /> {t(`${value}.title`)}
              </TooltipTrigger>
              <TooltipContent side='bottom'>
                {t(`${value}.title`)}
                <span className='ml-2 opacity-60'>{keyboard.label('layers')}</span>
              </TooltipContent>
            </Tooltip>
          ))}
        </TabsList>
        <TabsContent value='layers' className='flex min-h-0 flex-col'>
          <LayersPanel />
        </TabsContent>
        <TabsContent value='story' className='flex min-h-0 flex-col'>
          <StoryPanel />
        </TabsContent>
        <TabsContent value='glossary' keepMounted className='flex min-h-0 flex-col'>
          {project && (
            <GlossaryPanel key={project} project={project} active={panel === 'glossary'} />
          )}
        </TabsContent>
        <TabsContent value='review' className='flex min-h-0 flex-col'>
          {project && <ReviewPanel key={project} project={project} />}
        </TabsContent>
        <TabsContent value='agent' keepMounted className='flex min-h-0 flex-col'>
          <AgentPanel />
        </TabsContent>
      </Tabs>
    </aside>
  )
}
