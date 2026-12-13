import {
	Download,
	Eye,
	FolderInput,
	FolderOpen,
	LayoutDashboard,
	Maximize,
	Play,
	Redo2,
	Save,
	Trash2,
	Undo2,
} from "lucide-react";
import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router";
import { apiErrorCode, saveWorkflow } from "@/api/client";
import { toast } from "@/components/shared/Toaster";
import { Button } from "@/components/ui/button";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogFooter,
	DialogHeader,
	DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import {
	Popover,
	PopoverAnchor,
	PopoverContent,
} from "@/components/ui/popover";
import {
	Tooltip,
	TooltipContent,
	TooltipTrigger,
} from "@/components/ui/tooltip";
import { useJobStore } from "@/stores/job-store";
import { useUIStore } from "@/stores/ui-store";
import { selectIsDirty, useWorkflowStore } from "@/stores/workflow-store";
import type { WorkflowPort } from "@/types";
import { DiscardChangesDialog } from "./DiscardChangesDialog";
import { RunFromEditorDialog } from "./RunFromEditorDialog";

interface EditorToolbarProps {
	onAutoLayout: () => void;
	onFitView: () => void;
}

function ToolbarButton({
	icon: Icon,
	label,
	onClick,
	disabled,
}: {
	icon: React.ComponentType<{ className?: string }>;
	label: string;
	onClick: () => void;
	disabled?: boolean;
}) {
	return (
		<Tooltip>
			<TooltipTrigger asChild>
				<Button
					variant="ghost"
					size="icon"
					className="size-8"
					aria-label={label}
					onClick={onClick}
					disabled={disabled}
				>
					<Icon className="size-4" />
				</Button>
			</TooltipTrigger>
			<TooltipContent side="bottom">
				<span className="text-xs">{label}</span>
			</TooltipContent>
		</Tooltip>
	);
}

export function EditorToolbar({ onAutoLayout, onFitView }: EditorToolbarProps) {
	const { t } = useTranslation("editor");
	const navigate = useNavigate();
	const undo = useWorkflowStore((s) => s.undo);
	const redo = useWorkflowStore((s) => s.redo);
	const clear = useWorkflowStore((s) => s.clear);
	const nodeCount = useWorkflowStore((s) => s.nodes.length);
	const pastLength = useWorkflowStore((s) => s.past.length);
	const futureLength = useWorkflowStore((s) => s.future.length);
	const currentFile = useWorkflowStore((s) => s.currentFile);
	const openModal = useUIStore((s) => s.openModal);

	const [savePopoverOpen, setSavePopoverOpen] = useState(false);
	const [saveName, setSaveName] = useState("");
	const [saveDesc, setSaveDesc] = useState("");
	/** "Save as" name that already exists, waiting for the user to confirm replacing it. */
	const [replaceTarget, setReplaceTarget] = useState<string | null>(null);
	const [confirmClear, setConfirmClear] = useState(false);
	const [runDialogOpen, setRunDialogOpen] = useState(false);
	const [runInputs, setRunInputs] = useState<WorkflowPort[]>([]);
	const [running, setRunning] = useState(false);
	const runInFlightRef = useRef(false);

	const handleRun = async () => {
		if (runInFlightRef.current) return;
		const workflow = useWorkflowStore.getState().exportWorkflow();
		const inputs = workflow.interface?.inputs ?? [];
		const workflowName = currentFile?.name ?? "Editor workflow";

		if (inputs.length > 0) {
			setRunInputs(inputs);
			setRunDialogOpen(true);
		} else {
			runInFlightRef.current = true;
			setRunning(true);
			try {
				const jobId = await useJobStore
					.getState()
					.submitJob(workflow, { workflowName });
				useWorkflowStore.getState().setSubmittedJobId(jobId);
				toast.success(t("toolbar.toast.jobSubmitted"));
				void navigate("/jobs");
			} catch (err) {
				toast.error(
					err instanceof Error ? err.message : t("toolbar.toast.submitFailed"),
				);
			} finally {
				runInFlightRef.current = false;
				setRunning(false);
			}
		}
	};

	const reportSaveError = (err: unknown, name: string) => {
		if (apiErrorCode(err) === "workflow_name_is_preset") {
			toast.error(t("toolbar.toast.presetName", { name }));
		} else {
			toast.error(t("toolbar.toast.saveFailed"));
		}
	};

	const handleSave = async () => {
		if (currentFile) {
			try {
				const { nodes, edges, exportWorkflow } = useWorkflowStore.getState();
				// Write the file this workflow was loaded from: its JSON name may
				// be shared with another file (e.g. a copy made on disk).
				await saveWorkflow(currentFile.name, currentFile.description, exportWorkflow(), {
					filename: currentFile.filename,
					overwrite: true,
				});
				// A load or clear while the save ran replaces the current file.
				if (useWorkflowStore.getState().currentFile === currentFile) {
					useWorkflowStore.getState().markSaved({ nodes, edges });
				}
				toast.success(t("toolbar.toast.workflowSaved"));
			} catch (err) {
				reportSaveError(err, currentFile.filename.replace(/\.json$/, ""));
			}
		} else {
			setSavePopoverOpen(true);
		}
	};

	const handleSaveConfirm = async (overwrite = false) => {
		const name = saveName.trim();
		if (!name) return;
		try {
			const { nodes, edges, exportWorkflow, savedFingerprint } =
				useWorkflowStore.getState();
			const entry = await saveWorkflow(
				name,
				saveDesc.trim(),
				exportWorkflow(),
				overwrite ? { overwrite: true } : undefined,
			);
			// A workflow loaded or cleared while the save ran is not this file.
			if (useWorkflowStore.getState().savedFingerprint === savedFingerprint) {
				useWorkflowStore.getState().setCurrentFile({
					filename: entry.filename,
					name: entry.name,
					description: entry.description,
				});
				useWorkflowStore.getState().markSaved({ nodes, edges });
			}
			toast.success(t("toolbar.toast.workflowSaved"));
			setReplaceTarget(null);
			setSavePopoverOpen(false);
			setSaveName("");
			setSaveDesc("");
		} catch (err) {
			if (!overwrite && apiErrorCode(err) === "workflow_exists") {
				setReplaceTarget(name);
				return;
			}
			setReplaceTarget(null);
			reportSaveError(err, name.replace(/\.json$/, ""));
		}
	};

	const handleDownload = () => {
		const workflow = useWorkflowStore.getState().exportWorkflow();
		const json = JSON.stringify(workflow, null, 2);
		const blob = new Blob([json], { type: "application/json" });
		const url = URL.createObjectURL(blob);
		const a = document.createElement("a");
		a.href = url;
		a.download = currentFile?.filename ?? "workflow.json";
		a.click();
		URL.revokeObjectURL(url);
		toast.success(t("toolbar.toast.workflowDownloaded"));
	};

	return (
		<>
			<div className="absolute top-3 left-1/2 -translate-x-1/2 z-10 flex items-center gap-1 bg-card/90 backdrop-blur-md border border-border/50 rounded-lg px-2 py-1 shadow-lg">
				<ToolbarButton
					icon={Undo2}
					label={t("toolbar.undo")}
					onClick={undo}
					disabled={pastLength === 0}
				/>
				<ToolbarButton
					icon={Redo2}
					label={t("toolbar.redo")}
					onClick={redo}
					disabled={futureLength === 0}
				/>

				<div className="w-px h-5 bg-border/50 mx-1" />

				<ToolbarButton
					icon={LayoutDashboard}
					label={t("toolbar.autoLayout")}
					onClick={onAutoLayout}
				/>
				<ToolbarButton
					icon={Maximize}
					label={t("toolbar.fitView")}
					onClick={onFitView}
				/>

				<div className="w-px h-5 bg-border/50 mx-1" />

				<ToolbarButton
					icon={Trash2}
					label={t("toolbar.clear")}
					onClick={() => {
						if (selectIsDirty(useWorkflowStore.getState())) {
							setConfirmClear(true);
						} else {
							clear();
						}
					}}
				/>

				<Popover open={savePopoverOpen} onOpenChange={setSavePopoverOpen}>
					{/* An anchor, not a trigger: Save opens Save as itself only when no file is loaded. */}
					<PopoverAnchor asChild>
						<div>
							<ToolbarButton
								icon={Save}
								label={t("toolbar.save")}
								onClick={() => {
									void handleSave();
								}}
								disabled={nodeCount === 0}
							/>
						</div>
					</PopoverAnchor>
					<PopoverContent className="w-72" side="bottom" align="center">
						<div className="space-y-2">
							<p className="text-sm font-medium">
								{t("toolbar.saveDialog.title")}
							</p>
							<Input
								placeholder={t("toolbar.saveDialog.namePlaceholder")}
								value={saveName}
								onChange={(e) => {
									setSaveName(e.target.value);
								}}
								className="text-sm"
							/>
							<Input
								placeholder={t("toolbar.saveDialog.descriptionPlaceholder")}
								value={saveDesc}
								onChange={(e) => {
									setSaveDesc(e.target.value);
								}}
								className="text-sm"
							/>
							<div className="flex gap-2 justify-end">
								<Button
									variant="ghost"
									size="sm"
									onClick={() => {
										setSavePopoverOpen(false);
									}}
								>
									{t("toolbar.saveDialog.cancel")}
								</Button>
								<Button
									size="sm"
									onClick={() => {
										void handleSaveConfirm();
									}}
									disabled={!saveName.trim()}
								>
									{t("toolbar.saveDialog.confirm")}
								</Button>
							</div>
						</div>
					</PopoverContent>
				</Popover>

				<ToolbarButton
					icon={Download}
					label={t("toolbar.download")}
					onClick={handleDownload}
					disabled={nodeCount === 0}
				/>
				<ToolbarButton
					icon={FolderOpen}
					label={t("toolbar.load")}
					onClick={() => {
						openModal("presets");
					}}
				/>

				<div className="w-px h-5 bg-border/50 mx-1" />

				<ToolbarButton
					icon={Play}
					label={t("toolbar.runWorkflow")}
					onClick={() => {
						void handleRun();
					}}
					disabled={nodeCount === 0 || running}
				/>
				<ToolbarButton
					icon={FolderInput}
					label={t("toolbar.batchProcessing")}
					onClick={() => {
						openModal("batch");
					}}
					disabled={nodeCount === 0}
				/>
				<ToolbarButton
					icon={Eye}
					label={t("toolbar.preview")}
					onClick={() => {
						openModal("preview");
					}}
				/>
			</div>
			<RunFromEditorDialog
				open={runDialogOpen}
				onOpenChange={setRunDialogOpen}
				inputs={runInputs}
			/>
			<Dialog
				open={replaceTarget !== null}
				onOpenChange={(open) => {
					if (!open) setReplaceTarget(null);
				}}
			>
				<DialogContent>
					<DialogHeader>
						<DialogTitle>{t("toolbar.replaceDialog.title")}</DialogTitle>
						<DialogDescription>
							{t("toolbar.replaceDialog.description", {
								name: replaceTarget ?? "",
							})}
						</DialogDescription>
					</DialogHeader>
					<DialogFooter>
						<Button
							variant="outline"
							onClick={() => {
								setReplaceTarget(null);
							}}
						>
							{t("toolbar.replaceDialog.cancel")}
						</Button>
						<Button
							variant="destructive"
							onClick={() => void handleSaveConfirm(true)}
						>
							{t("toolbar.replaceDialog.confirm")}
						</Button>
					</DialogFooter>
				</DialogContent>
			</Dialog>
			<DiscardChangesDialog
				open={confirmClear}
				onCancel={() => {
					setConfirmClear(false);
				}}
				onDiscard={() => {
					setConfirmClear(false);
					clear();
				}}
			/>
		</>
	);
}
