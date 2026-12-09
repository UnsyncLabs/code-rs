/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import { Disposable } from '../../../../base/common/lifecycle.js';
import Severity from '../../../../base/common/severity.js';
import { URI } from '../../../../base/common/uri.js';
import { localize, localize2 } from '../../../../nls.js';
import { Action2, registerAction2 } from '../../../../platform/actions/common/actions.js';
import { ICommandService } from '../../../../platform/commands/common/commands.js';
import { ConfigurationScope, Extensions as ConfigurationExtensions, IConfigurationRegistry } from '../../../../platform/configuration/common/configurationRegistry.js';
import { IConfigurationService } from '../../../../platform/configuration/common/configuration.js';
import { IDialogService } from '../../../../platform/dialogs/common/dialogs.js';
import { areSameExtensions } from '../../../../platform/extensionManagement/common/extensionManagementUtil.js';
import { ServicesAccessor } from '../../../../platform/instantiation/common/instantiation.js';
import { INotificationService } from '../../../../platform/notification/common/notification.js';
import { IOpenerService } from '../../../../platform/opener/common/opener.js';
import { IProgressService, ProgressLocation } from '../../../../platform/progress/common/progress.js';
import { Registry } from '../../../../platform/registry/common/platform.js';
import { IStorageService, StorageScope, StorageTarget } from '../../../../platform/storage/common/storage.js';
import { hasTauriGlobalApi, isTauri, tauriInvoke } from '../../../../platform/tauri/common/tauri.js';
import { IWorkbenchContribution } from '../../../common/contributions.js';
import { IWorkbenchExtensionManagementService } from '../../../services/extensionManagement/common/extensionManagement.js';

/**
 * Optional GitHub Copilot.
 *
 * code-rs does not ship Copilot: its runtime dependencies are proprietary. The command
 * "Install GitHub Copilot (Optional)" builds the MIT-licensed extension source of this release on
 * the user's machine with their own Node.js and npm (`services/copilot_plugin.rs`), then
 * registers the result like any other installed extension. Uninstalling it is the normal
 * extension uninstall.
 */

const INSTALL_COMMAND = 'codeRs.copilot.install';
const NODE_PATH_SETTING = 'codeRs.copilot.nodePath';
/** code-rs version the installed Copilot was built for; set only by this installer. */
const BUILT_FOR_KEY = 'codeRs.copilot.builtFor';
const COPILOT_ID = 'GitHub.copilot-chat';

/** The code-rs version (not the VS Code version of the workbench): the Copilot source is per release. */
async function appVersion(): Promise<string> {
	return (await tauriInvoke<{ currentVersion: string }>('updater_info')).currentVersion;
}

interface ICopilotProgress {
	readonly step: 'download' | 'install' | 'build' | 'package' | 'extract';
	readonly detail?: string;
}

interface ITauriChannel<T> {
	onmessage: (message: T) => void;
}

interface ITauriChannelWindow {
	__TAURI__?: { core?: { Channel?: new <T>() => ITauriChannel<T> } };
}

if (isTauri()) {
	Registry.as<IConfigurationRegistry>(ConfigurationExtensions.Configuration).registerConfiguration({
		id: 'codeRsCopilot',
		order: 16,
		title: localize('codeRsCopilotTitle', "GitHub Copilot (Optional)"),
		type: 'object',
		properties: {
			[NODE_PATH_SETTING]: {
				type: 'string',
				default: '',
				scope: ConfigurationScope.MACHINE,
				markdownDescription: localize('codeRsCopilotNodePath', "code-rs does not include GitHub Copilot. [Install GitHub Copilot](command:{0}) builds it on this computer with Node.js 22.14 or newer and npm. Path of the Node.js executable (or its folder) to use; leave empty to find it automatically.", INSTALL_COMMAND),
			}
		}
	});
}

function stepLabel(step: ICopilotProgress['step']): string {
	switch (step) {
		case 'download': return localize('codeRsCopilotStepDownload', "Downloading the Copilot source…");
		case 'install': return localize('codeRsCopilotStepInstall', "Installing dependencies from npm (this takes a few minutes)…");
		case 'build': return localize('codeRsCopilotStepBuild', "Building the extension…");
		case 'package': return localize('codeRsCopilotStepPackage', "Packaging the extension…");
		case 'extract': return localize('codeRsCopilotStepExtract', "Installing the extension…");
	}
}

async function installCopilot(accessor: ServicesAccessor): Promise<void> {
	const dialogService = accessor.get(IDialogService);
	const notificationService = accessor.get(INotificationService);
	const progressService = accessor.get(IProgressService);
	const configurationService = accessor.get(IConfigurationService);
	const extensionManagementService = accessor.get(IWorkbenchExtensionManagementService);
	const storageService = accessor.get(IStorageService);
	const commandService = accessor.get(ICommandService);
	const openerService = accessor.get(IOpenerService);

	const nodePath = configurationService.getValue<string>(NODE_PATH_SETTING) || undefined;
	let node: { node: string; version: string };
	try {
		node = await tauriInvoke<{ node: string; version: string }>('copilot_plugin_find_node', { nodePath });
	} catch (error) {
		const { result } = await dialogService.prompt<'download' | 'settings' | undefined>({
			type: Severity.Warning,
			message: localize('codeRsCopilotNoNode', "Node.js is needed to build GitHub Copilot"),
			detail: String(error),
			buttons: [
				{ label: localize('codeRsCopilotDownloadNode', "Download Node.js"), run: () => 'download' },
				{ label: localize('codeRsCopilotOpenSettings', "Open Settings"), run: () => 'settings' },
			],
			cancelButton: { label: localize('codeRsCopilotClose', "Close"), run: () => undefined },
		});
		if (result === 'download') {
			await openerService.open(URI.parse('https://nodejs.org/en/download'));
		} else if (result === 'settings') {
			await commandService.executeCommand('workbench.action.openSettings', NODE_PATH_SETTING);
		}
		return;
	}

	const version = await appVersion();
	const installed = (await extensionManagementService.getInstalled()).find(e => areSameExtensions(e.identifier, { id: COPILOT_ID }));
	const { confirmed } = await dialogService.confirm({
		type: Severity.Info,
		message: installed
			? localize('codeRsCopilotRebuildQuestion', "Rebuild GitHub Copilot for code-rs {0}?", version)
			: localize('codeRsCopilotInstallQuestion', "Install GitHub Copilot?"),
		detail: localize('codeRsCopilotInstallDetail', "code-rs downloads the open-source Copilot extension of this release and builds it on this computer with Node.js {0} ({1}). Its dependencies, some of them proprietary GitHub packages, are downloaded from npm under their own licenses.\n\nIt takes a few minutes and about 1.5 GB of temporary disk space. Using Copilot needs a GitHub account with Copilot access, under GitHub's terms.", node.version, node.node),
		primaryButton: installed ? localize('codeRsCopilotRebuild', "Rebuild") : localize('codeRsCopilotInstall', "Install"),
	});
	if (!confirmed) {
		return;
	}

	let result: { path: string; version: string };
	try {
		result = await progressService.withProgress({
			location: ProgressLocation.Notification,
			title: localize('codeRsCopilotProgressTitle', "GitHub Copilot"),
			cancellable: true,
		}, async progress => {
			const Channel = (globalThis as unknown as ITauriChannelWindow).__TAURI__?.core?.Channel;
			if (!hasTauriGlobalApi() || !Channel) {
				throw new Error('window.__TAURI__.core.Channel is not available');
			}
			const onProgress = new Channel<ICopilotProgress>();
			onProgress.onmessage = message => progress.report({ message: message.detail ? `${stepLabel(message.step)} ${message.detail}` : stepLabel(message.step) });
			return tauriInvoke<{ path: string; version: string }>('copilot_plugin_install', { request: { nodePath }, onProgress });
		}, () => tauriInvoke('copilot_plugin_cancel'));
	} catch (error) {
		if (String(error).startsWith('cancelled')) {
			return;
		}
		notificationService.error(localize('codeRsCopilotFailed', "Could not install GitHub Copilot: {0}", String(error)));
		return;
	}

	try {
		// A different version lives in another folder: uninstalling it removes that folder.
		if (installed && installed.location.fsPath !== result.path) {
			await extensionManagementService.uninstall(installed);
		}
		await extensionManagementService.installFromLocation(URI.file(result.path));
	} catch (error) {
		notificationService.error(localize('codeRsCopilotFailed', "Could not install GitHub Copilot: {0}", String(error)));
		return;
	}
	storageService.store(BUILT_FOR_KEY, version, StorageScope.APPLICATION, StorageTarget.MACHINE);
	notificationService.prompt(Severity.Info, localize('codeRsCopilotInstalled', "GitHub Copilot {0} is installed. Sign in with GitHub from the chat to use it.", result.version), [
		{ label: localize('codeRsCopilotOpenChat', "Open Chat"), run: () => commandService.executeCommand('workbench.action.chat.open') },
	]);
}

/**
 * After a code-rs update, offers to rebuild a Copilot that this installer built for an older
 * version: Copilot uses proposed APIs, which change between workbench versions.
 */
export class TauriCopilotContribution extends Disposable implements IWorkbenchContribution {

	static readonly ID = 'workbench.contrib.tauriCopilot';

	constructor(
		@IStorageService storageService: IStorageService,
		@IWorkbenchExtensionManagementService extensionManagementService: IWorkbenchExtensionManagementService,
		@INotificationService notificationService: INotificationService,
		@ICommandService commandService: ICommandService,
	) {
		super();
		const builtFor = storageService.get(BUILT_FOR_KEY, StorageScope.APPLICATION);
		if (!isTauri() || !builtFor) {
			return;
		}
		Promise.all([appVersion(), extensionManagementService.getInstalled()]).then(([version, installed]) => {
			if (builtFor === version) {
				return;
			}
			if (!installed.some(e => areSameExtensions(e.identifier, { id: COPILOT_ID }))) {
				storageService.remove(BUILT_FOR_KEY, StorageScope.APPLICATION);
				return;
			}
			notificationService.prompt(Severity.Info, localize('codeRsCopilotOutdated', "GitHub Copilot was built for code-rs {0}. Rebuild it for {1} so that it keeps working.", builtFor, version), [
				{ label: localize('codeRsCopilotRebuildNow', "Rebuild"), run: () => commandService.executeCommand(INSTALL_COMMAND) },
			]);
		});
	}
}

registerAction2(class extends Action2 {
	constructor() {
		super({
			id: INSTALL_COMMAND,
			title: localize2('codeRsInstallCopilot', "Install GitHub Copilot (Optional)…"),
			category: localize2('codeRsCategory', "code-rs"),
			f1: true,
		});
	}

	run(accessor: ServicesAccessor): Promise<void> {
		return installCopilot(accessor);
	}
});
