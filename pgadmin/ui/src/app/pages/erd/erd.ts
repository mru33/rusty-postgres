import { Component, computed, effect, inject, signal } from '@angular/core';
import { ConnectionPicker } from '../../components/connection-picker/connection-picker';
import { ErdRelation, ErdStore, ErdTable } from '../../core/erd.store';
import { ProfilesStore } from '../../core/profiles.store';

type PointerState =
  | {
      mode: 'drag';
      id: string;
      startClientX: number;
      startClientY: number;
      startX: number;
      startY: number;
    }
  | {
      mode: 'pan';
      startClientX: number;
      startClientY: number;
      startX: number;
      startY: number;
    }
  | null;

interface RelationPath extends ErdRelation {
  path: string;
  labelX: number;
  labelY: number;
}

@Component({
  selector: 'app-erd',
  imports: [ConnectionPicker],
  templateUrl: './erd.html',
  styleUrl: './erd.css',
})
export class Erd {
  protected readonly profiles = inject(ProfilesStore);
  protected readonly store = inject(ErdStore);

  protected readonly pointer = signal<PointerState>(null);
  protected readonly zoomPercent = computed(() => Math.round(this.store.zoom() * 100));

  protected readonly relationPaths = computed<RelationPath[]>(() => {
    const byId = new Map(this.store.tables().map((table) => [table.id, table]));
    return this.store.relations().map((relation) => {
      const source = byId.get(relation.sourceId);
      const target = byId.get(relation.targetId);
      if (!source || !target) {
        return { ...relation, path: '', labelX: 0, labelY: 0 };
      }
      const sourceX = source.x + source.width;
      const sourceY = source.y + 30;
      const targetX = target.x;
      const targetY = target.y + 30;
      const middleX = (sourceX + targetX) / 2;
      return {
        ...relation,
        path: `M ${sourceX} ${sourceY} C ${middleX} ${sourceY}, ${middleX} ${targetY}, ${targetX} ${targetY}`,
        labelX: middleX,
        labelY: (sourceY + targetY) / 2 - 4,
      };
    });
  });

  protected readonly selectedRelations = computed(() => {
    const selected = this.store.selectedId();
    return this.store
      .relations()
      .filter((relation) => relation.sourceId === selected || relation.targetId === selected);
  });

  constructor() {
    effect(() => {
      const profile = this.profiles.activeProfile();
      if (profile) {
        this.store.load(profile.id);
      } else {
        this.store.clear();
      }
    });
  }

  protected startDrag(event: PointerEvent, table: ErdTable): void {
    if (event.button !== 0) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    this.store.select(table.id);
    this.pointer.set({
      mode: 'drag',
      id: table.id,
      startClientX: event.clientX,
      startClientY: event.clientY,
      startX: table.x,
      startY: table.y,
    });
  }

  protected startPan(event: PointerEvent): void {
    if (event.button !== 0) {
      return;
    }
    this.pointer.set({
      mode: 'pan',
      startClientX: event.clientX,
      startClientY: event.clientY,
      startX: this.store.panX(),
      startY: this.store.panY(),
    });
  }

  protected onPointerMove(event: PointerEvent): void {
    const state = this.pointer();
    if (!state) {
      return;
    }
    const zoom = this.store.zoom();
    const dx = (event.clientX - state.startClientX) / zoom;
    const dy = (event.clientY - state.startClientY) / zoom;

    if (state.mode === 'drag') {
      this.store.moveTable(
        state.id,
        Math.round((state.startX + dx) * 10) / 10,
        Math.round((state.startY + dy) * 10) / 10,
      );
    } else {
      this.store.setPan(state.startX + dx, state.startY + dy);
    }
  }

  protected endPointer(): void {
    this.pointer.set(null);
  }

  protected onWheel(event: WheelEvent): void {
    event.preventDefault();
    this.store.zoomBy(event.deltaY < 0 ? 1.1 : 0.9);
  }

  protected select(tableId: string): void {
    this.store.select(tableId);
  }
}
