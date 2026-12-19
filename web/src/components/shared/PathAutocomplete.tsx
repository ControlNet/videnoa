import { FileText, FolderOpen, Loader2 } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { FsEntry } from "@/api/client";
import { browseDirectory } from "@/api/client";
import { Input } from "@/components/ui/input";
import {
	Popover,
	PopoverAnchor,
	PopoverContent,
} from "@/components/ui/popover";
import { cn } from "@/lib/utils";
import { splitPathInput, withTrailingSeparator } from "./path-input-utils";

interface PathAutocompleteProps {
	value: string;
	onChange: (path: string) => void;
	className?: string;
}

export function PathAutocomplete({
	value,
	onChange,
	className,
}: PathAutocompleteProps) {
	const { t } = useTranslation("common");
	const [open, setOpen] = useState(false);
	const [suggestions, setSuggestions] = useState<FsEntry[]>([]);
	const [loading, setLoading] = useState(false);
	const [failed, setFailed] = useState(false);
	const debounceRef = useRef<ReturnType<typeof setTimeout>>(null);
	const fetchIdRef = useRef(0);

	const fetchSuggestions = useCallback((input: string) => {
		if (debounceRef.current) clearTimeout(debounceRef.current);
		// Entries listed for the previous input belong to another directory:
		// drop them and any lookup in flight now, not when the debounce ends,
		// so none can be picked meanwhile.
		fetchIdRef.current += 1;
		setSuggestions([]);
		setFailed(false);
		setLoading(true);
		debounceRef.current = setTimeout(() => {
			const id = ++fetchIdRef.current;

			// Split input into directory part + filename prefix for partial matching.
			// e.g. "/home/user/Do" → dir="/home/user/", namePrefix="do"
			const { dir, namePrefix } = splitPathInput(input);

			setLoading(true);
			browseDirectory(dir, namePrefix)
				.then((entries) => {
					if (id !== fetchIdRef.current) return;
					const filtered = namePrefix
						? entries.filter((e) => e.name.toLowerCase().startsWith(namePrefix))
						: entries;
					setSuggestions(filtered);
					setFailed(false);
					setLoading(false);
					setOpen(true);
				})
				.catch(() => {
					if (id !== fetchIdRef.current) return;
					// Say so: an empty list would read as "nothing in this folder".
					setSuggestions([]);
					setFailed(true);
					setLoading(false);
					setOpen(true);
				});
		}, 300);
	}, []);

	useEffect(() => {
		return () => {
			if (debounceRef.current) clearTimeout(debounceRef.current);
		};
	}, []);

	// Closing on purpose also drops any pending or in-flight lookup, which
	// would otherwise reopen the popup when it answers.
	const dismiss = useCallback(() => {
		if (debounceRef.current) clearTimeout(debounceRef.current);
		fetchIdRef.current += 1;
		setLoading(false);
		setOpen(false);
	}, []);

	const handleInputChange = useCallback(
		(e: React.ChangeEvent<HTMLInputElement>) => {
			const v = e.target.value;
			onChange(v);
			fetchSuggestions(v);
		},
		[onChange, fetchSuggestions],
	);

	const handleSelect = useCallback(
		(entry: FsEntry) => {
			if (entry.is_dir) {
				const dirPath = withTrailingSeparator(entry.path);
				onChange(dirPath);
				fetchSuggestions(dirPath);
			} else {
				onChange(entry.path);
				dismiss();
			}
		},
		[onChange, fetchSuggestions, dismiss],
	);

	const handleFocus = useCallback(() => {
		fetchSuggestions(value);
	}, [fetchSuggestions, value]);

	const handleKeyDown = useCallback(
		(e: React.KeyboardEvent) => {
			if (e.key === "Escape") dismiss();
		},
		[dismiss],
	);

	return (
		<Popover
			open={open}
			onOpenChange={(nextOpen) => {
				if (nextOpen) setOpen(true);
				else dismiss();
			}}
		>
			<PopoverAnchor asChild>
				<Input
					type="text"
					value={value}
					onChange={handleInputChange}
					onFocus={handleFocus}
					onBlur={dismiss}
					onKeyDown={handleKeyDown}
					className={cn("bg-background/50 border-border/50 px-1.5", className)}
					placeholder={t("pathAutocomplete.placeholder")}
				/>
			</PopoverAnchor>
			<PopoverContent
				className="w-[var(--radix-popover-trigger-width)] p-0"
				align="start"
				sideOffset={2}
				onOpenAutoFocus={(e) => {
					e.preventDefault();
				}}
			>
				<div className="max-h-[180px] overflow-y-auto">
					{loading && suggestions.length === 0 && (
						<div className="flex items-center justify-center py-3">
							<Loader2 className="size-3.5 animate-spin text-muted-foreground" />
							<span className="sr-only">{t("pathAutocomplete.loading")}</span>
						</div>
					)}
					{!loading && failed && (
						<div role="alert" className="px-2 py-2 text-xs text-destructive">
							{t("pathAutocomplete.error")}
						</div>
					)}
					{!loading && !failed && suggestions.length === 0 && (
						<div className="px-2 py-2 text-xs text-muted-foreground">
							{t("pathAutocomplete.empty")}
						</div>
					)}
					{suggestions.map((entry) => (
						<button
							key={entry.path}
							type="button"
							className="flex w-full items-center gap-1.5 px-2 py-1 text-left text-xs hover:bg-accent/50 transition-colors cursor-pointer"
							onMouseDown={(e) => {
								e.preventDefault();
							}}
							onClick={() => {
								handleSelect(entry);
							}}
						>
							{entry.is_dir ? (
								<FolderOpen className="size-3 shrink-0 text-amber-500" />
							) : (
								<FileText className="size-3 shrink-0 text-muted-foreground" />
							)}
							<span className="truncate">{entry.name}</span>
						</button>
					))}
				</div>
			</PopoverContent>
		</Popover>
	);
}
