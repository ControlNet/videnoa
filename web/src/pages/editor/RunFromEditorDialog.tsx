import { Loader2, Play } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router";
import { PortField } from "@/components/shared/PortField";
import type { ParamValue } from "@/components/shared/port-field-utils";
import {
	applyWorkflowInputValues,
	buildDefaults,
	getDefaultValue,
	InvalidParamError,
	ownValue,
} from "@/components/shared/port-field-utils";
import { toast } from "@/components/shared/Toaster";
import { Button } from "@/components/ui/button";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogHeader,
	DialogTitle,
} from "@/components/ui/dialog";
import { formatErrorWithPrefix } from "@/lib/presentation-error";
import { useJobStore } from "@/stores/job-store";
import { useWorkflowStore } from "@/stores/workflow-store";
import type { WorkflowPort } from "@/types";

interface RunFromEditorDialogProps {
	open: boolean;
	onOpenChange: (open: boolean) => void;
	inputs: WorkflowPort[];
}

export function RunFromEditorDialog({
	open,
	onOpenChange,
	inputs,
}: RunFromEditorDialogProps) {
	const { t } = useTranslation("editor");
	const navigate = useNavigate();
	const [paramValues, setParamValues] = useState<Record<string, ParamValue>>(
		{},
	);
	const [submitting, setSubmitting] = useState(false);
	// The toolbar opens this dialog through `open`, which never calls
	// `onOpenChange(true)`, so reset the values whenever `open` turns true.
	const [wasOpen, setWasOpen] = useState(false);
	if (open !== wasOpen) {
		setWasOpen(open);
		if (open) setParamValues(buildDefaults(inputs));
	}

	// Changes whenever the dialog opens or closes. A submission made before
	// that answers into a dialog the user has already left: it must not close
	// the one open now or navigate away from it.
	const openCycleRef = useRef(0);
	useEffect(() => {
		openCycleRef.current += 1;
	}, [open]);

	const handleParamChange = useCallback((name: string, value: ParamValue) => {
		setParamValues((prev) => ({ ...prev, [name]: value }));
	}, []);

	const handleSubmit = useCallback(async () => {
		const openCycle = openCycleRef.current;
		setSubmitting(true);
		try {
			const workflowState = useWorkflowStore.getState();
			const { documentGeneration } = workflowState;
			const workflow = workflowState.exportWorkflow();
			const workflowName = workflowState.currentFile?.name ?? "Editor workflow";
			const modifiedWorkflow = applyWorkflowInputValues(
				workflow,
				inputs,
				paramValues,
			);
			const jobId = await useJobStore.getState().submitJob(modifiedWorkflow, {
				workflowName,
			});
			toast.success(t("runDialog.success.submitted"));
			// Another workflow loaded (or the canvas cleared) meanwhile: the job
			// is not this canvas's, and the user has moved on from this dialog.
			if (useWorkflowStore.getState().documentGeneration !== documentGeneration) {
				return;
			}
			useWorkflowStore.getState().setSubmittedJobId(jobId);
			if (openCycle !== openCycleRef.current) return;
			onOpenChange(false);
			void navigate("/jobs");
		} catch (err: unknown) {
			toast.error(
				err instanceof InvalidParamError
					? t(
							err.portType === "Int"
								? "runDialog.errors.invalidInt"
								: "runDialog.errors.invalidFloat",
							{ name: err.portName },
						)
					: formatErrorWithPrefix(t("runDialog.errors.submitPrefix"), err),
			);
		} finally {
			setSubmitting(false);
		}
	}, [inputs, navigate, onOpenChange, paramValues, t]);

	return (
		<Dialog open={open} onOpenChange={onOpenChange}>
			<DialogContent className="max-w-md">
				<DialogHeader>
					<DialogTitle>{t("runDialog.title")}</DialogTitle>
					<DialogDescription>{t("runDialog.description")}</DialogDescription>
				</DialogHeader>

				<div className="space-y-3">
					<p className="text-xs font-medium text-muted-foreground uppercase tracking-wider">
						{t("runDialog.parameters.title")}
					</p>
					<div className="space-y-3">
						{inputs.map((port) => (
							<PortField
								key={port.name}
								port={port}
								value={ownValue(paramValues, port.name) ?? getDefaultValue(port)}
								onChange={(v) => {
									handleParamChange(port.name, v);
								}}
							/>
						))}
					</div>
				</div>

				<Button
					className="w-full"
					onClick={() => {
						void handleSubmit();
					}}
					disabled={submitting}
				>
					{submitting ? (
						<Loader2 className="h-3.5 w-3.5 animate-spin" />
					) : (
						<Play className="h-3.5 w-3.5" />
					)}
					{submitting
						? t("runDialog.actions.submitting")
						: t("runDialog.actions.run")}
				</Button>
			</DialogContent>
		</Dialog>
	);
}
