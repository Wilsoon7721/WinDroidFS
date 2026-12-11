package dev.wilsoon.windroidfs.link

import android.content.Context
import android.os.Build
import android.os.Environment
import android.os.storage.StorageManager

object StorageVolumes {
    fun extra(context: Context): List<StorageRoot> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return emptyList()
        val manager = context.getSystemService(StorageManager::class.java) ?: return emptyList()
        return manager.storageVolumes
            .filter { !it.isPrimary }
            .filter { it.state == Environment.MEDIA_MOUNTED || it.state == Environment.MEDIA_MOUNTED_READ_ONLY }
            .mapNotNull { volume ->
                val dir = volume.directory ?: return@mapNotNull null
                StorageRoot(
                    id = volume.uuid ?: dir.name,
                    label = volume.getDescription(context).orEmpty(),
                    removable = volume.isRemovable,
                    dir = dir,
                )
            }
    }
}
